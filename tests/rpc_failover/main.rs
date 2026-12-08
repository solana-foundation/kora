mod dead_primary;

#[path = "../src/common/mod.rs"]
mod common;

use common::{harness_context_behind_primary_rpc, KoraSpec, TestContext};
use std::{
    net::TcpListener,
    sync::{
        atomic::{AtomicUsize, Ordering},
        OnceLock,
    },
};

static PRIMARY_RPC_URL: OnceLock<String> = OnceLock::new();
static PRIMARY_CONNECTIONS: AtomicUsize = AtomicUsize::new(0);

fn closing_primary_rpc_url() -> &'static str {
    PRIMARY_RPC_URL.get_or_init(|| {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind primary");
        let url = format!("http://{}/", listener.local_addr().expect("primary address"));
        std::thread::spawn(move || {
            for connection in listener.incoming() {
                PRIMARY_CONNECTIONS.fetch_add(1, Ordering::SeqCst);
                drop(connection);
            }
        });
        url
    })
}

pub fn primary_connections() -> usize {
    PRIMARY_CONNECTIONS.load(Ordering::SeqCst)
}

pub async fn ctx() -> TestContext {
    harness_context_behind_primary_rpc(
        KoraSpec {
            config: "tests/src/common/fixtures/kora-test.toml",
            signers: "tests/src/common/fixtures/signers.toml",
            initialize_payments_atas: false,
        },
        closing_primary_rpc_url(),
    )
    .await
}
