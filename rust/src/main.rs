use std::{env, error::Error, io};

use nemo_lb::LoadBalancer;
use tokio::net::TcpListener;

const DEFAULT_BACKENDS: &str =
    "http://127.0.0.1:8000,http://127.0.0.1:8001";

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("nemo-lb: {error}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn Error>> {
    let host = env::var("HOST")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "0.0.0.0".to_owned());
    let port = env::var("PORT")
        .ok()
        .filter(|value| !value.is_empty())
        .map(|value| value.parse::<u16>())
        .transpose()?
        .unwrap_or(8002);
    let backend_config = env::var("BACKENDS")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_BACKENDS.to_owned());
    let backends: Vec<String> = backend_config
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect();

    let listener = TcpListener::bind((host.as_str(), port)).await?;
    let lb = LoadBalancer::new(backends.clone())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    println!("NemoChonk load balancer listening on http://{host}:{port}");
    println!("Backends: {}", backends.join(", "));
    lb.serve(listener).await?;
    Ok(())
}
