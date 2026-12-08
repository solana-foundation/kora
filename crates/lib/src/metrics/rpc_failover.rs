use prometheus::{Counter, CounterVec, Gauge, GaugeVec, Opts};
use std::sync::OnceLock;

static RPC_FAILOVER_METRICS: OnceLock<RpcFailoverMetrics> = OnceLock::new();

pub struct RpcFailoverMetrics {
    pub failovers_total: CounterVec,
    pub circuit_open: GaugeVec,
}

impl RpcFailoverMetrics {
    fn new() -> Self {
        let failovers_total = CounterVec::new(
            Opts::new(
                "rpc_failovers_total",
                "Solana RPC calls moved to the next endpoint after this endpoint failed",
            )
            .namespace("kora"),
            &["endpoint"],
        )
        .unwrap_or_else(|e| {
            log::error!("Failed to create rpc_failovers_total metric: {e:?}");
            panic!("Metrics initialization failed - cannot continue")
        });

        let circuit_open = GaugeVec::new(
            Opts::new(
                "rpc_endpoint_circuit_open",
                "1 while the circuit breaker of this Solana RPC endpoint is open or half-open",
            )
            .namespace("kora"),
            &["endpoint"],
        )
        .unwrap_or_else(|e| {
            log::error!("Failed to create rpc_endpoint_circuit_open metric: {e:?}");
            panic!("Metrics initialization failed - cannot continue")
        });

        if let Err(e) = prometheus::register(Box::new(failovers_total.clone())) {
            log::error!("Failed to register rpc_failovers_total metric: {e:?}");
        }
        if let Err(e) = prometheus::register(Box::new(circuit_open.clone())) {
            log::error!("Failed to register rpc_endpoint_circuit_open metric: {e:?}");
        }

        Self { failovers_total, circuit_open }
    }

    pub fn get() -> &'static RpcFailoverMetrics {
        RPC_FAILOVER_METRICS.get_or_init(RpcFailoverMetrics::new)
    }

    pub fn endpoint(endpoint_index: usize) -> (Counter, Gauge) {
        let metrics = Self::get();
        let label = endpoint_index.to_string();
        (
            metrics.failovers_total.with_label_values(&[&label]),
            metrics.circuit_open.with_label_values(&[&label]),
        )
    }
}
