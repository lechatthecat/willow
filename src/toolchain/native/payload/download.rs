use anyhow::{Result, anyhow};
use std::time::Duration;

// Do not enable automatic decompression: the pin identifies the raw payload.
pub(super) fn config() -> ureq::config::Config {
    ureq::Agent::config_builder()
        .https_only(true)
        .max_redirects(10)
        .timeout_global(Some(Duration::from_secs(120)))
        .build()
}

pub(super) fn transfer(agent: &ureq::Agent, url: &str, mut output: std::fs::File) -> Result<()> {
    let mut response = agent
        .get(url)
        .call()
        .map_err(|error| anyhow!("native_fetch_failed: {url}: {error}"))?;
    // Stream into the private temporary file. fetch_with verifies its digest
    // before publishing it, and removes it on any transfer or integrity error.
    std::io::copy(&mut response.body_mut().as_reader(), &mut output)
        .map_err(|error| anyhow!("native_fetch_failed: {url}: reading/writing payload: {error}"))?;
    Ok(())
}

#[cfg(test)]
mod tests;
