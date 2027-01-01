//! Check the key exchange reported by Cloudflare and HTTPS connectivity to GitHub.

use anyhow::{Context, Result, ensure};
use std::time::Duration;

const TRACE: &str = "https://pq.cloudflareresearch.com/cdn-cgi/trace";
const GITHUB: &str = "https://api.github.com";
const USER_AGENT: &str = "kage-pq-probe";

fn print_kex(stack: &str, trace: &str) -> Result<()> {
    let kex = trace
        .lines()
        .find(|line| line.starts_with("kex="))
        .context("Cloudflare trace omitted kex")?;
    println!("{stack} Cloudflare {kex}");
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let client = kage::http::client_builder()
        .timeout(Duration::from_secs(20))
        .user_agent(USER_AGENT)
        .build()?;
    let trace = client
        .get(TRACE)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    print_kex("rustls", &trace)?;
    let status = client.get(GITHUB).send().await?.status();
    println!("rustls GitHub HTTP {status}");
    ensure!(status.is_success(), "GitHub returned {status}");

    let telegram = teloxide::net::default_reqwest_settings()
        .user_agent(USER_AGENT)
        .build()?;
    let trace = telegram
        .get(TRACE)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    print_kex("native-tls", &trace)?;
    let status = telegram.get(GITHUB).send().await?.status();
    println!("native-tls GitHub HTTP {status}");
    ensure!(status.is_success(), "GitHub returned {status}");
    Ok(())
}
