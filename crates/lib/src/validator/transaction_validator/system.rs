use super::TransactionValidator;
use crate::{
    error::KoraError,
    transaction::{ParsedSystemInstructionData, ParsedSystemInstructionType},
};
use solana_sdk::pubkey::Pubkey;
use solana_system_interface::program::ID as SYSTEM_PROGRAM_ID;
use std::collections::HashMap;

impl TransactionValidator {
    pub(super) fn validate_system_fee_payer_usage(
        &self,
        system_instructions: &HashMap<
            ParsedSystemInstructionType,
            Vec<ParsedSystemInstructionData>,
        >,
    ) -> Result<(), KoraError> {
        if !self.allow_durable_transactions
            && system_instructions
                .contains_key(&ParsedSystemInstructionType::SystemAdvanceNonceAccount)
        {
            return Err(KoraError::InvalidTransaction(
                "Durable transactions (nonce-based) are not allowed".to_string(),
            ));
        }

        deny_fee_payer!(system_instructions, ParsedSystemInstructionType::SystemTransfer,
            ParsedSystemInstructionData::SystemTransfer { sender, .. } =>
            *sender == self.fee_payer_pubkey,
            unless self.fee_payer_policy.system.allow_transfer,
            "Fee payer cannot be used for 'System Transfer'");

        deny_fee_payer!(system_instructions, ParsedSystemInstructionType::SystemAssign,
            ParsedSystemInstructionData::SystemAssign { authority, .. } =>
            *authority == self.fee_payer_pubkey,
            unless self.fee_payer_policy.system.allow_assign,
            "Fee payer cannot be used for 'System Assign'");

        for instruction in
            system_instructions.get(&ParsedSystemInstructionType::SystemAssign).unwrap_or(&vec![])
        {
            if let ParsedSystemInstructionData::SystemAssign { account, authority, owner } =
                instruction
            {
                if *account == self.fee_payer_pubkey && *owner != SYSTEM_PROGRAM_ID {
                    return Err(KoraError::InvalidTransaction(
                        "Fee payer cannot be reassigned to a program other than the System program"
                            .to_string(),
                    ));
                }
                self.validate_owner_program(
                    "Assign",
                    owner,
                    *account == self.fee_payer_pubkey || *authority == self.fee_payer_pubkey,
                )?;
            }
        }

        deny_fee_payer!(system_instructions, ParsedSystemInstructionType::SystemAllocate,
            ParsedSystemInstructionData::SystemAllocate { account, .. } =>
            *account == self.fee_payer_pubkey,
            unless self.fee_payer_policy.system.allow_allocate,
            "Fee payer cannot be used for 'System Allocate'");

        for instruction in
            system_instructions.get(&ParsedSystemInstructionType::SystemAllocate).unwrap_or(&vec![])
        {
            if let ParsedSystemInstructionData::SystemAllocate { account, owner: Some(owner) } =
                instruction
            {
                self.validate_owner_program(
                    "AllocateWithSeed",
                    owner,
                    *account == self.fee_payer_pubkey,
                )?;
            }
        }

        for instruction in system_instructions
            .get(&ParsedSystemInstructionType::SystemCreateAccount)
            .unwrap_or(&vec![])
        {
            if let ParsedSystemInstructionData::SystemCreateAccount {
                payer,
                owner,
                base,
                new_account,
                ..
            } = instruction
            {
                if *new_account == self.fee_payer_pubkey {
                    return Err(KoraError::InvalidTransaction(
                        "Fee payer cannot be the account created by 'System Create Account'"
                            .to_string(),
                    ));
                }

                let fee_payer_participates =
                    *payer == self.fee_payer_pubkey || *base == Some(self.fee_payer_pubkey);
                if fee_payer_participates && !self.fee_payer_policy.system.allow_create_account {
                    return Err(KoraError::InvalidTransaction(
                        "Fee payer cannot be used for 'System Create Account'".to_string(),
                    ));
                }

                self.validate_owner_program("CreateAccount", owner, fee_payer_participates)?;
            }
        }

        deny_fee_payer!(system_instructions, ParsedSystemInstructionType::SystemInitializeNonceAccount,
            ParsedSystemInstructionData::SystemInitializeNonceAccount { nonce_account, .. } =>
            *nonce_account == self.fee_payer_pubkey,
            "Fee payer account cannot be initialized as a nonce account");

        deny_fee_payer!(system_instructions, ParsedSystemInstructionType::SystemInitializeNonceAccount,
            ParsedSystemInstructionData::SystemInitializeNonceAccount { nonce_authority, .. } =>
            *nonce_authority == self.fee_payer_pubkey,
            unless self.fee_payer_policy.system.nonce.allow_initialize,
            "Fee payer cannot be used for 'System Initialize Nonce Account'");

        deny_fee_payer!(system_instructions, ParsedSystemInstructionType::SystemAdvanceNonceAccount,
            ParsedSystemInstructionData::SystemAdvanceNonceAccount { nonce_authority, extra_signers, .. } =>
            self.fee_payer_signs(nonce_authority, extra_signers),
            unless self.fee_payer_policy.system.nonce.allow_advance,
            "Fee payer cannot be used for 'System Advance Nonce Account'");

        deny_fee_payer!(system_instructions, ParsedSystemInstructionType::SystemAuthorizeNonceAccount,
            ParsedSystemInstructionData::SystemAuthorizeNonceAccount { nonce_authority, extra_signers, .. } =>
            self.fee_payer_signs(nonce_authority, extra_signers),
            unless self.fee_payer_policy.system.nonce.allow_authorize,
            "Fee payer cannot be used for 'System Authorize Nonce Account'");

        // Note: SystemUpgradeNonceAccount not validated - no authority parameter

        deny_fee_payer!(system_instructions, ParsedSystemInstructionType::SystemWithdrawNonceAccount,
            ParsedSystemInstructionData::SystemWithdrawNonceAccount { nonce_account, nonce_authority, recipient, extra_signers, .. } =>
            self.fee_payer_signs(nonce_authority, extra_signers)
                || *nonce_account == self.fee_payer_pubkey
                || *recipient == self.fee_payer_pubkey,
            unless self.fee_payer_policy.system.nonce.allow_withdraw,
            "Fee payer cannot be used for 'System Withdraw Nonce Account'");

        Ok(())
    }

    /// With sponsor_only_programs set, an owner outside allowed_programs is accepted when the fee
    /// payer is not involved, as long as the owner may run in the transaction.
    fn validate_owner_program(
        &self,
        instruction: &str,
        owner: &Pubkey,
        fee_payer_involved: bool,
    ) -> Result<(), KoraError> {
        let owner_allowed = self.allow_all_programs
            || self.allowed_programs.contains(owner)
            || (!fee_payer_involved && self.program_may_run(owner));
        if !owner_allowed {
            return Err(KoraError::InvalidTransaction(format!(
                "{instruction} owner program {owner} is not in the allowed programs list"
            )));
        }
        if self.disallowed_accounts.contains(owner) {
            return Err(KoraError::InvalidTransaction(format!(
                "{instruction} owner program {owner} is in the disallowed accounts list"
            )));
        }
        Ok(())
    }
}
