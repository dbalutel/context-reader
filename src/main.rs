#![cfg_attr(not(test), expect(dead_code, reason = "later tasks use the rest; this fails once nothing is unused"))]
#![cfg_attr(test, allow(dead_code))]

mod config;
mod http;
mod passkeys;
mod storage;

use std::{error::Error, net::SocketAddr, process::ExitCode};

use config::Config;

fn main() -> ExitCode {
    match Config::from_env().map_err(Into::into).and_then(serve) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

#[tokio::main]
async fn serve(config: Config) -> Result<(), Box<dyn Error>> {
    for folder in ["books", "covers"] {
        std::fs::create_dir_all(config.data.join(folder))?;
    }
    let listener = tokio::net::TcpListener::bind((config.host.as_str(), config.port)).await?;
    println!(
        "Context Reader on http://{}:{} (data: {}, AI: {})",
        config.host,
        config.port,
        config.data.display(),
        config.api_key.is_some()
    );
    let app = http::router(http::App::new(config));
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await?;
    Ok(())
}
