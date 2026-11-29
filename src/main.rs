#![cfg_attr(not(test), expect(dead_code, reason = "later tasks use the rest; this fails once nothing is unused"))]
#![cfg_attr(test, allow(dead_code))]

mod accounts;
mod claude;
mod cli;
mod config;
mod http;
mod library;
mod lookup;
mod passkeys;
mod storage;
mod text;

use std::{env, error::Error, net::SocketAddr, process::ExitCode};

use config::Config;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match Config::from_env().map_err(Into::into).and_then(|config| run(config, &args)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn run(config: Config, args: &[&str]) -> Result<(), Box<dyn Error>> {
    match args {
        [] => serve(config),
        ["add-user", name] => Ok(cli::add_user(&config.data, name)?),
        ["set-password", name] => Ok(cli::set_password(&config.data, name)?),
        ["check-data"] => Ok(cli::check_data(&config.data)?),
        _ => Err("Usage: context-reader [add-user NAME | set-password NAME | check-data]".into()),
    }
}

#[tokio::main]
async fn serve(config: Config) -> Result<(), Box<dyn Error>> {
    // reqwest needs this before its first client is made; it only fails if it's already set
    let _ = rustls::crypto::ring::default_provider().install_default();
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
    let app = http::router(http::App::new(config)?);
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await?;
    Ok(())
}
