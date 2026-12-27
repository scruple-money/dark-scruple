//! The node, without any user interface

use mimalloc::MiMalloc;

pub mod app;
pub mod cli;
pub mod logging;
mod rpc_server;

use app::App;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

/// Must be called before any threads are started
pub fn configure_mimalloc() {
    // Tune mimalloc via environment variables
    // SAFETY: called before any threads are started, so no other thread can
    // concurrently read or write the process environment.
    unsafe {
        // Limit how many abandoned pages stay cached before returning them to the OS.
        std::env::set_var("MIMALLOC_ABANDONED_PAGE_LIMIT", "4");
        // Reset abandoned pages so their physical memory is released quickly.
        std::env::set_var("MIMALLOC_ABANDONED_PAGE_RESET", "1");
        // Cap the number of huge arenas we keep around to bound reserved memory.
        std::env::set_var("MIMALLOC_ARENA_LIMIT", "4");
        // Allow mimalloc to allocate from any NUMA node for better balance.
        std::env::set_var("MIMALLOC_USE_NUMA_NODES", "all");
        // Commit new pages immediately to avoid first-use page fault latency.
        std::env::set_var("MIMALLOC_EAGER_COMMIT", "1");
        // Commit entire regions up front rather than piecemeal to reduce faults.
        std::env::set_var("MIMALLOC_EAGER_REGION_COMMIT", "1");
        // Keep up to 32 segments cached for quick reuse before releasing to the OS.
        std::env::set_var("MIMALLOC_SEGMENT_CACHE", "32");
        // Prefer allocating from large OS pages (2MB) when the system supports it.
        std::env::set_var("MIMALLOC_LARGE_OS_PAGES", "1");
        // Reserve a handful of huge OS pages at startup to back large heaps.
        std::env::set_var("MIMALLOC_RESERVE_HUGE_OS_PAGES", "4");
        // Keep freed pages committed instead of resetting to avoid extra madvise calls.
        std::env::set_var("MIMALLOC_PAGE_RESET", "0");
        // Likewise, keep whole segments committed to reduce release/reacquire churn.
        std::env::set_var("MIMALLOC_SEGMENT_RESET", "0");
    }
}

/// Start the node, and its servers.
/// Any task that stops leaves the node unable to make progress, and is
/// reported through `fatal_error_tx`.
pub fn start(
    config: cli::Config,
    fatal_error_tx: dark_scruple::node::FatalErrorTx,
) -> Result<App, app::Error> {
    let app_config = app::Config {
        add_peers: config.add_peers,
        datadir: config.datadir,
        main_chain: config.main_chain,
        mine: config.mine,
        miner: config.miner,
        pool: config.pool,
        mnemonic_seed_phrase_path: config.mnemonic_seed_phrase_path,
        net_addr: config.net_addr,
        server_names: config.server_names,
        wallet_dir: config.wallet_dir,
    };
    App::new(app_config, fatal_error_tx.clone()).inspect(|app| {
        if let Some(addr) = config.wallet_server {
            let node = dark_scruple::node::Node::clone(&app.node);
            app.runtime.spawn(dark_scruple::node::supervise(
                "Wallet server",
                async move {
                    let listener = tokio::net::TcpListener::bind(&addr)
                        .await
                        .map_err(|err| {
                        std::io::Error::new(
                            err.kind(),
                            format!("cannot listen on {addr}: {err}"),
                        )
                    })?;
                    tracing::info!("serving wallets on http://{addr}");
                    dark_scruple::wallet_server::run(node, listener).await
                },
                fatal_error_tx.clone(),
            ));
        }
        // spawn rpc server
        app.runtime.spawn({
            let app = app.clone();
            async move {
                tracing::info!("starting RPC server at `{}`", config.rpc_addr);
                if let Err(err) = rpc_server::run_server(
                    app,
                    config.private_rpc_addr,
                    config.rpc_addr,
                )
                .await
                {
                    let err = dark_scruple::node::TaskError {
                        task: "RPC server",
                        err: format!("{err:#}"),
                    };
                    let _send_err: Result<(), _> =
                        fatal_error_tx.unbounded_send(err);
                }
            }
        });
    })
}
