use crate::common::*;
use jsonrpsee::rpc_params;
use solana_sdk::signer::Signer;

#[tokio::test]
async fn test_get_blockhash_served_by_secondary() {
    let ctx = crate::ctx().await;

    let response: serde_json::Value =
        ctx.rpc_call("getBlockhash", rpc_params![]).await.expect("Failed to get blockhash");

    response.assert_success();
    response.assert_valid_blockhash();
    assert!(crate::primary_connections() > 0, "Kora never tried the primary endpoint");
}

#[tokio::test]
async fn test_sign_transaction_skips_the_primary_once_its_breaker_opens() {
    let ctx = crate::ctx().await;
    let sender = SenderTestHelper::get_test_sender_keypair();
    let fee_payer = FeePayerTestHelper::get_fee_payer_pubkey();
    let token_mint = USDCMintTestHelper::get_test_usdc_mint_pubkey();

    let transaction = ctx
        .transaction_builder()
        .with_fee_payer(fee_payer)
        .with_signer(&sender)
        .with_spl_transfer(
            &token_mint,
            &sender.pubkey(),
            &fee_payer,
            tests::common::helpers::get_fee_for_default_transaction_in_usdc(),
        )
        .with_unique_transfer(&sender.pubkey())
        .build()
        .await
        .expect("Failed to create signed test transaction");

    let sign = || async {
        let response: serde_json::Value = ctx
            .rpc_call("signTransaction", rpc_params![transaction.clone()])
            .await
            .expect("signTransaction should succeed through the secondary endpoint");
        assert!(response["signed_transaction"].as_str().is_some());
    };

    for _ in 0..3 {
        sign().await;
    }
    let connections = crate::primary_connections();
    assert!(connections > 0, "Kora never tried the primary endpoint");

    for _ in 0..5 {
        sign().await;
    }
    assert_eq!(
        crate::primary_connections(),
        connections,
        "Kora kept calling the primary while its breaker was open"
    );
}

#[tokio::test]
async fn test_sign_and_send_transaction_served_by_secondary() {
    let ctx = crate::ctx().await;
    let sender = SenderTestHelper::get_test_sender_keypair();
    let fee_payer = FeePayerTestHelper::get_fee_payer_pubkey();
    let token_mint = USDCMintTestHelper::get_test_usdc_mint_pubkey();

    let transaction = ctx
        .transaction_builder()
        .with_fee_payer(fee_payer)
        .with_signer(&sender)
        .with_spl_transfer(
            &token_mint,
            &sender.pubkey(),
            &fee_payer,
            tests::common::helpers::get_fee_for_default_transaction_in_usdc(),
        )
        .with_unique_transfer(&sender.pubkey())
        .build()
        .await
        .expect("Failed to create signed test transaction");

    let response: serde_json::Value = ctx
        .rpc_call("signAndSendTransaction", rpc_params![transaction])
        .await
        .expect("signAndSendTransaction should succeed through the secondary endpoint");
    assert!(response["signed_transaction"].as_str().is_some());
    assert!(crate::primary_connections() > 0, "Kora never tried the primary endpoint");
}
