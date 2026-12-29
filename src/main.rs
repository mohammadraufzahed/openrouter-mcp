mod catalog;
mod config;
mod error;
mod jobs;
mod mcp;
mod media;
mod schema;
mod tools;
mod upstream;

use std::sync::Arc;

use tools::App;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[tokio::main(flavor = "multi_thread")]
async fn main() {
    async_main().await;
}

async fn async_main() {
    let cfg = match config::load_config() {
        Ok(c) => Arc::new(c),
        Err(e) => {
            eprintln!("openrouter-mcp: {}", e.message);
            std::process::exit(2);
        }
    };
    let shared = Arc::new(config::Shared::new());
    let upstream = match upstream::Upstream::new(cfg.clone(), shared.clone()) {
        Ok(u) => Arc::new(u),
        Err(e) => {
            eprintln!("openrouter-mcp: {}", e.message);
            std::process::exit(2);
        }
    };
    let catalog = Arc::new(catalog::Catalog::new(cfg.clone(), upstream.clone()));
    let jobs_dir = cfg.state_dir.join("jobs");
    if let Err(e) = smol::fs::create_dir_all(&jobs_dir).await {
        eprintln!("openrouter-mcp: cannot create {}: {e}", jobs_dir.display());
        std::process::exit(2);
    }
    let app = App {
        cfg,
        shared,
        upstream,
        catalog,
        jobs: Arc::new(jobs::JobRegistry::new(jobs_dir)),
        tasks: Arc::new(jobs::TaskRegistry::new()),
    };
    mcp::run(&app).await;
}
