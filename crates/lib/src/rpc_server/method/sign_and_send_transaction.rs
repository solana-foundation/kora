use crate::{
    rpc::WsConfirmationClient,
    rpc_server::middleware_utils::default_sig_verify,
    transaction::{RespondAfter, TransactionUtil, VersionedTransactionResolved},
    KoraError,
};
use serde::{Deserialize, Serialize};
use solana_client::nonblocking::rpc_client::RpcClient;
use solana_keychain::SolanaSigner;
use std::sync::Arc;

#[cfg(not(test))]
use crate::state::{get_config, select_request_signer_with_signer_key};

#[cfg(test)]
use crate::state::select_request_signer_with_signer_key;
#[cfg(test)]
use crate::tests::config_mock::mock_state::get_config;

#[derive(Debug, Deserialize)]
pub struct SignAndSendTransactionRequest {
    pub transaction: String,
    /// Optional signer signer_key to ensure consistency across related RPC calls
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signer_key: Option<String>,
    /// Whether to verify signatures during simulation (defaults to false)
    #[serde(default = "default_sig_verify")]
    pub sig_verify: bool,
    /// Optional user ID for usage tracking (required when pricing is free and usage tracking is enabled)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    /// The lifecycle milestone to wait for before responding (defaults to "confirmed"):
    /// "confirmed" waits for on-chain confirmation, "sent" returns once the RPC node
    /// accepts the transaction, "signed" returns as soon as signing completes and
    /// broadcasts in the background.
    #[serde(default)]
    pub respond_after: RespondAfter,
}

#[derive(Debug, Clone, Serialize)]
pub struct SignAndSendTransactionResponse {
    pub signed_transaction: String,
    /// Public key of the signer used (for client consistency)
    pub signer_pubkey: String,
    /// Transaction signature
    pub signature: String,
}

pub async fn sign_and_send_transaction(
    rpc_client: &Arc<RpcClient>,
    request: SignAndSendTransactionRequest,
) -> Result<SignAndSendTransactionResponse, KoraError> {
    sign_and_send_transaction_with_ws(rpc_client, None, request).await
}

pub(crate) async fn sign_and_send_transaction_with_ws(
    rpc_client: &Arc<RpcClient>,
    ws_confirm: Option<&WsConfirmationClient>,
    request: SignAndSendTransactionRequest,
) -> Result<SignAndSendTransactionResponse, KoraError> {
    let transaction = TransactionUtil::decode_b64_transaction(&request.transaction)?;

    let config = &get_config()?;

    let signer = select_request_signer_with_signer_key(request.signer_key.as_deref())?;

    let sig_verify = request.sig_verify || config.kora.force_sig_verify;
    let mut resolved_transaction = VersionedTransactionResolved::from_transaction(
        &transaction,
        config,
        rpc_client,
        sig_verify,
        None,
    )
    .await?;

    let (signature, signed_transaction) = resolved_transaction
        .sign_and_send_transaction_with_ws(
            config,
            &signer,
            rpc_client,
            request.respond_after,
            request.user_id.as_deref(),
            ws_confirm,
        )
        .await?;

    Ok(SignAndSendTransactionResponse {
        signed_transaction,
        signer_pubkey: signer.pubkey().to_string(),
        signature,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{
        common::{setup_or_get_test_signer, setup_or_get_test_usage_limiter, RpcMockBuilder},
        config_mock::ConfigMockBuilder,
        transaction_mock::create_mock_encoded_transaction,
    };
    use solana_transaction::versioned::TransactionVersion;

    #[tokio::test]
    async fn test_sign_and_send_transaction_decode_error() {
        let _m = ConfigMockBuilder::new().build_and_setup();
        let _ = setup_or_get_test_signer();

        let _ = setup_or_get_test_usage_limiter().await;

        let rpc_client = Arc::new(RpcMockBuilder::new().build());

        let request = SignAndSendTransactionRequest {
            transaction: "invalid_base64!@#$".to_string(),
            signer_key: None,
            sig_verify: true,
            user_id: None,
            respond_after: RespondAfter::Confirmed,
        };

        let result = sign_and_send_transaction(&rpc_client, request).await;

        assert!(result.is_err(), "Should fail with decode error");
    }

    #[tokio::test]
    async fn test_sign_and_send_transaction_invalid_signer_key() {
        let _m = ConfigMockBuilder::new().build_and_setup();
        let _ = setup_or_get_test_signer();

        let _ = setup_or_get_test_usage_limiter().await;

        let rpc_client = Arc::new(RpcMockBuilder::new().build());

        let request = SignAndSendTransactionRequest {
            transaction: create_mock_encoded_transaction(),
            signer_key: Some("invalid_pubkey".to_string()),
            sig_verify: true,
            user_id: None,
            respond_after: RespondAfter::Confirmed,
        };

        let result = sign_and_send_transaction(&rpc_client, request).await;

        assert!(result.is_err(), "Should fail with invalid signer key");
        let error = result.unwrap_err();
        assert!(matches!(error, KoraError::ValidationError(_)), "Should return ValidationError");
    }

    #[tokio::test]
    async fn test_sign_and_send_transaction_respond_after_signed_decode_error() {
        let _m = ConfigMockBuilder::new().build_and_setup();
        let _ = setup_or_get_test_signer();

        let _ = setup_or_get_test_usage_limiter().await;

        let rpc_client = Arc::new(RpcMockBuilder::new().build());

        let request = SignAndSendTransactionRequest {
            transaction: "invalid_base64!@#$".to_string(),
            signer_key: None,
            sig_verify: true,
            user_id: None,
            respond_after: RespondAfter::Signed,
        };

        let result = sign_and_send_transaction(&rpc_client, request).await;

        assert!(result.is_err(), "Should fail with decode error");
    }

    #[tokio::test]
    async fn test_sign_and_send_transaction_respond_after_signed_invalid_signer_key() {
        let _m = ConfigMockBuilder::new().build_and_setup();
        let _ = setup_or_get_test_signer();

        let _ = setup_or_get_test_usage_limiter().await;

        let rpc_client = Arc::new(RpcMockBuilder::new().build());

        let request = SignAndSendTransactionRequest {
            transaction: create_mock_encoded_transaction(),
            signer_key: Some("invalid_pubkey".to_string()),
            sig_verify: true,
            user_id: None,
            respond_after: RespondAfter::Signed,
        };

        let result = sign_and_send_transaction(&rpc_client, request).await;

        assert!(result.is_err(), "Should fail with invalid signer key");
        let error = result.unwrap_err();
        assert!(matches!(error, KoraError::ValidationError(_)), "Should return ValidationError");
    }

    #[test]
    fn test_respond_after_deserialization() {
        let request: SignAndSendTransactionRequest =
            serde_json::from_str(r#"{"transaction": "abc"}"#).unwrap();
        assert_eq!(request.respond_after, RespondAfter::Confirmed);

        let request: SignAndSendTransactionRequest =
            serde_json::from_str(r#"{"transaction": "abc", "respond_after": "sent"}"#).unwrap();
        assert_eq!(request.respond_after, RespondAfter::Sent);

        let request: SignAndSendTransactionRequest =
            serde_json::from_str(r#"{"transaction": "abc", "respond_after": "signed"}"#).unwrap();
        assert_eq!(request.respond_after, RespondAfter::Signed);

        let result = serde_json::from_str::<SignAndSendTransactionRequest>(
            r#"{"transaction": "abc", "respond_after": "finalized"}"#,
        );
        assert!(result.is_err(), "Unknown respond_after milestone should be rejected");
    }

    #[tokio::test]
    async fn test_sign_and_send_transaction_rejects_disallowed_transaction_version() {
        let _m = ConfigMockBuilder::new()
            .with_allowed_transaction_versions(vec![TransactionVersion::Number(0)])
            .build_and_setup();
        let _ = setup_or_get_test_signer();
        let _ = setup_or_get_test_usage_limiter().await;

        let rpc_client = Arc::new(RpcMockBuilder::new().with_simulation().build());

        let request = SignAndSendTransactionRequest {
            transaction: create_mock_encoded_transaction(),
            signer_key: None,
            sig_verify: false,
            user_id: None,
            respond_after: RespondAfter::default(),
        };

        let result = sign_and_send_transaction(&rpc_client, request).await;

        assert_eq!(
            result.unwrap_err(),
            KoraError::InvalidTransaction("Transaction version is not allowed".to_string())
        );
    }
}
