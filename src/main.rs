#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "reveil=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    if let Err(error) = reveil::cli::run().await {
        eprintln!("reveil: {error:#}");
        std::process::exit(1);
    }
    if reveil::cli::output_failed() {
        std::process::exit(1);
    }
}
