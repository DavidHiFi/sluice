//! The Discord message sent when a torrent joins the list.

use std::time::Duration;

use anyhow::{Result, anyhow, bail};

/// Only Discord's own message address is accepted, so a typo cannot send names elsewhere.
pub fn webhook(address: &str) -> Result<url::Url> {
    let parsed = url::Url::parse(address.trim()).map_err(|_| anyhow!("that is not a Discord webhook address"))?;
    let host = parsed.host_str().unwrap_or_default();
    let discord = ["discord.com", "discordapp.com"]
        .iter()
        .any(|d| host == *d || host.strip_suffix(d).is_some_and(|sub| sub.ends_with('.')));
    if parsed.scheme() != "https" || !discord || !parsed.path().starts_with("/api/webhooks/") {
        bail!("that is not a Discord webhook address");
    }
    Ok(parsed)
}

fn message(name: &str, folder: &str) -> serde_json::Value {
    serde_json::json!({
        "username": "Seamless Download Manager",
        "embeds": [{
            "title": name.chars().take(250).collect::<String>(),
            "description": "Added to the download list",
            "color": 0x89b4fa,
            "fields": [{ "name": "Folder", "value": folder.chars().take(1000).collect::<String>() }],
        }],
        "allowed_mentions": { "parse": [] },
    })
}

pub async fn torrent_added(address: &str, name: &str, folder: &str) -> Result<()> {
    let client = reqwest::Client::builder().timeout(Duration::from_secs(20)).build()?;
    // The address is a secret, so it is taken out of any error.
    let answer = client.post(webhook(address)?).json(&message(name, folder)).send().await.map_err(|e| e.without_url())?;
    answer.error_for_status().map_err(|e| e.without_url())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_discord_gets_the_message() {
        assert!(webhook("https://discord.com/api/webhooks/1/abc").is_ok());
        assert!(webhook(" https://ptb.discord.com/api/webhooks/1/abc ").is_ok());
        for bad in [
            "http://discord.com/api/webhooks/1/abc",
            "https://discord.com.evil.test/api/webhooks/1/abc",
            "https://evildiscord.com/api/webhooks/1/abc",
            "https://discord.com/channels/1",
            "hello",
        ] {
            assert!(webhook(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_message_pings_nobody_and_fits() {
        let sent = message(&format!("@everyone {}", "x".repeat(900)), "D:\\Torrents");
        assert_eq!(sent["allowed_mentions"]["parse"], serde_json::json!([]));
        assert!(sent["embeds"][0]["title"].as_str().unwrap().len() <= 256);
    }
}
