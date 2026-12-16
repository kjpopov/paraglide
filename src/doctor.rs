//! `paraglide doctor`: check what Paraglide needs on this computer, and say how to fix what's missing.

use std::process::Command;

fn line(ok: bool, what: &str, detail: &str) {
    println!("{} {what:<16} {detail}", if ok { "✓" } else { "✗" });
}

fn found(tool: &str) -> bool {
    #[cfg(windows)]
    let probe = Command::new("where").arg(tool).output();
    #[cfg(not(windows))]
    let probe = Command::new("sh").args(["-c", &format!("command -v {tool}")]).output();
    probe.is_ok_and(|o| o.status.success())
}

pub async fn run() -> anyhow::Result<()> {
    let model = std::path::Path::new("models/ggml-small.bin");
    match std::fs::metadata(model) {
        Ok(m) => line(true, "Speech model", &format!("models/ggml-small.bin ({} MB)", m.len() / 1_048_576)),
        Err(_) => line(false, "Speech model", "missing: download ggml-small.bin into models/ (see README, Download)"),
    }

    match crate::llm::key("openrouter") {
        Err(_) => line(false, "OpenRouter key", "not set: paste it in Settings (the gear), or see README, Your API key"),
        Ok(_) => match crate::llm::Client::new()?.openrouter_credit().await {
            Ok((used, Some(limit))) if used >= limit => {
                line(false, "OpenRouter key", &format!("over its limit: ${used:.2} of ${limit:.2}; raise it at openrouter.ai → Keys"))
            }
            Ok((used, Some(limit))) => line(true, "OpenRouter key", &format!("works: ${used:.2} of ${limit:.2} used")),
            Ok((used, None)) => line(true, "OpenRouter key", &format!("works: ${used:.2} used, no limit set")),
            Err(e) => line(false, "OpenRouter key", &format!("{e:#}")),
        },
    }
    line(true, "Speech on GPU", if cfg!(feature = "gpu") { "yes (Vulkan)" } else { "no: this build runs Whisper on the CPU (slower)" });

    #[cfg(target_os = "linux")]
    {
        let mic = Command::new("pactl").arg("get-default-source").output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        match mic.filter(|m| !m.is_empty()) {
            Some(m) => line(true, "Microphone", &m),
            None => line(false, "Microphone", "no default input: pick one in Settings → Sound"),
        }
        let session = std::env::var("XDG_SESSION_TYPE").unwrap_or_default();
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        line(session == "wayland" && desktop.contains("GNOME"), "Desktop", &format!("{desktop} on {session} (GNOME on Wayland is what's tested)"));
        let portal = Command::new("busctl").args(["--user", "status", "org.freedesktop.portal.Desktop"]).output().is_ok_and(|o| o.status.success());
        line(portal, "Screen portal", if portal { "xdg-desktop-portal is running" } else { "xdg-desktop-portal isn't running: install xdg-desktop-portal-gnome" });
        for (tool, why) in [("pw-record", "listening (pipewire)"), ("gtk-launch", "opening apps (gtk3)"), ("xdg-open", "opening websites (xdg-utils)")] {
            line(found(tool), tool, why);
        }
        let speak = found("spd-say") || found("espeak-ng");
        line(speak, "Spoken replies", if speak { "spd-say or espeak-ng found" } else { "optional: install speech-dispatcher or espeak-ng" });
        line(found("secret-tool"), "Keyring", "optional: secret-tool (libsecret) keeps the key out of files");
    }
    #[cfg(windows)]
    {
        use cpal::traits::{DeviceTrait, HostTrait};
        match cpal::default_host().default_input_device() {
            Some(d) => line(true, "Microphone", &d.description().map(|d| d.name().to_string()).unwrap_or_else(|_| "default".into())),
            None => line(false, "Microphone", "no microphone found: check Settings → Privacy → Microphone"),
        }
    }
    Ok(())
}
