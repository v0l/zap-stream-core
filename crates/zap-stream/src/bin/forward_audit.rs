use anyhow::{Context, Result};
use clap::Parser;
use serde::Deserialize;
use zap_stream::forward_audit::{audit_database, render};
use zap_stream_db::ZapStreamDb;

#[derive(Parser, Debug)]
#[command(name = "forward-audit")]
#[command(
    about = "Lists stored forward targets that fail validation. Exit 0 when none, 1 when some are found"
)]
struct Args {
    #[arg(long = "connection")]
    connection: Option<String>,

    #[arg(long = "config", default_value = "config.yaml")]
    config: String,

    #[arg(long = "json")]
    json: bool,
}

#[derive(Debug, Deserialize)]
struct ConfigOverseer {
    database: String,
}

#[derive(Debug, Deserialize)]
struct ConfigFile {
    overseer: ConfigOverseer,
}

fn resolve_connection(args: &Args) -> Result<String> {
    if let Some(c) = &args.connection {
        return Ok(c.clone());
    }
    let cfg: ConfigFile = config::Config::builder()
        .add_source(config::File::with_name(&args.config))
        .add_source(config::Environment::with_prefix("APP"))
        .build()
        .context("loading config file")?
        .try_deserialize()
        .context("parsing config file (overseer.database)")?;
    Ok(cfg.overseer.database)
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let db = ZapStreamDb::new(&resolve_connection(&args)?).await?;
    let findings = audit_database(&db).await?;
    print!("{}", render(&findings, args.json));
    if !findings.is_empty() {
        std::process::exit(1);
    }
    Ok(())
}
