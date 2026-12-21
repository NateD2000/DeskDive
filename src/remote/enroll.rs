//! Fork (phone approval, step 4): pairs one phone, and only with a real click
//! on this computer. Secrets go in the credentials file; the public passkey and
//! the phone's id go in remote.json beside it.
use std::{path::Path, sync::Arc, time::Duration};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::{
    phone::{HttpRelay, Phone, Relay},
    seal::{self, Key},
    verify::Passkey,
};
use crate::config::{AppConfig, CredentialsStore, EnvFileStore, RemoteApprovalConfig, SecretValue};

/// Set on the relay as its DEVICE_TOKEN secret too.
pub const TOKEN: &str = "DESKDIVE_RELAY_TOKEN";
const KEY_NAME: &str = "DESKDIVE_PHONE_KEY";
const FILE: &str = "remote.json";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Enrolled {
    relay_url: String,
    device: String,
    phone: String,
    passkey: Passkey,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Reply {
    Enrolled { passkey: Passkey, phone: String },
}

fn secret(store: &EnvFileStore, name: &str) -> Result<Option<String>, String> {
    Ok(store
        .lookup(name)
        .map_err(|e| e.to_string())?
        .map(|value| value.expose().to_owned()))
}

/// The computer's relay token, made the first time.
pub fn relay_token(store: &EnvFileStore) -> Result<String, String> {
    if let Some(token) = secret(store, TOKEN)? {
        return Ok(token);
    }
    let token = URL_SAFE_NO_PAD.encode(seal::random::<32>()?);
    store
        .store(TOKEN, &SecretValue::new(token.clone()))
        .map_err(|e| e.to_string())?;
    Ok(token)
}

fn relay(config: &RemoteApprovalConfig, store: &EnvFileStore) -> Result<HttpRelay, String> {
    let origin = config
        .origin()
        .ok_or("Set relay_url under [remote_approval] first")?;
    HttpRelay::new(origin, relay_token(store)?)
}

/// The enrolled phone, when phone approval is on and a phone is paired with
/// this relay. Anything missing or broken means the desk decides alone.
pub fn load(root: &Path, app: &AppConfig) -> Option<Arc<Phone>> {
    let config = &app.remote_approval;
    if !config.enabled {
        return None;
    }
    let store = EnvFileStore::new(root.join("env"));
    let found = (|| -> Result<Arc<Phone>, String> {
        let text = std::fs::read_to_string(root.join(FILE)).map_err(|e| e.to_string())?;
        let enrolled: Enrolled = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        let origin = config.origin().ok_or("relay_url is not set")?;
        if enrolled.relay_url != origin.as_str() {
            return Err("The phone was paired with another relay. Enroll it again.".into());
        }
        let key: Key = URL_SAFE_NO_PAD
            .decode(secret(&store, KEY_NAME)?.ok_or("The phone key is missing")?)
            .map_err(|e| e.to_string())?
            .try_into()
            .map_err(|_| "The phone key is damaged")?;
        Ok(Arc::new(Phone::new(
            Arc::new(relay(config, &store)?),
            origin,
            enrolled.device,
            key,
            enrolled.passkey,
            Duration::from_secs(config.window_secs),
            config.max_requests_per_hour,
            config.local_only_apps.clone(),
        )))
    })();
    found
        .inspect_err(|error| tracing::warn!("Phone approval is off: {error}"))
        .ok()
}

pub async fn enroll(root: &Path, app: &AppConfig) -> Result<(), String> {
    let store = EnvFileStore::new(root.join("env"));
    let config = &app.remote_approval;
    let relay = relay(config, &store)?;
    let origin = config.origin().ok_or("relay_url is not set")?;
    let device = URL_SAFE_NO_PAD.encode(seal::random::<16>()?);
    let phone_token = URL_SAFE_NO_PAD.encode(seal::random::<32>()?);
    let key: Key = seal::random()?;
    let hash = hex(&Sha256::digest(&phone_token));
    // From here the old phone can do nothing.
    relay.enroll(&hash).await?;
    let link = format!(
        "{origin}#enroll.{device}.{phone_token}.{}",
        URL_SAFE_NO_PAD.encode(key)
    );
    println!("{}", qr(&link)?);
    println!("Scan this with your phone's camera, then follow the page. It waits 10 minutes.");
    println!("Only scan it yourself: whoever has this code can pair a phone.");
    let request = seal::seal(
        &key,
        "request",
        &device,
        json!({"kind": "enroll"}).to_string().as_bytes(),
    )?;
    let http = Arc::new(relay);
    let relay: Arc<dyn Relay> = http.clone();
    let answer = super::phone::post(&relay, &key, &device, &request, Duration::from_secs(600))
        .await?
        .ok_or("No phone answered in time")?;
    let Ok(Reply::Enrolled { passkey, phone }) = serde_json::from_slice(&answer) else {
        return Err("The phone's answer did not check out".into());
    };
    let phone = crate::uia::clean(&phone).unwrap_or_else(|| "A phone".into());
    if !confirm_here(&phone).await? {
        let _ = http.revoke().await;
        return Err("Not paired".into());
    }
    let enrolled = Enrolled {
        relay_url: origin.to_string(),
        device,
        phone: phone.clone(),
        passkey,
    };
    store
        .store(KEY_NAME, &SecretValue::new(URL_SAFE_NO_PAD.encode(key)))
        .map_err(|e| e.to_string())?;
    let text = serde_json::to_string_pretty(&enrolled).map_err(|e| e.to_string())?;
    std::fs::write(root.join(FILE), text).map_err(|e| e.to_string())?;
    crate::audit::record("phone_enrolled", json!({"phone": phone}));
    println!("Paired {phone}. Restart DeskDive, and set enabled = true under [remote_approval].");
    Ok(())
}

pub async fn revoke(root: &Path, app: &AppConfig) -> Result<(), String> {
    let store = EnvFileStore::new(root.join("env"));
    let told = match relay(&app.remote_approval, &store) {
        Ok(relay) => relay.revoke().await,
        Err(error) => Err(error),
    };
    store.remove(KEY_NAME).map_err(|e| e.to_string())?;
    match std::fs::remove_file(root.join(FILE)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string()),
        _ => {}
    }
    crate::audit::record("phone_revoked", json!({}));
    match told {
        Ok(()) => println!("Unpaired. The phone can no longer approve anything."),
        Err(error) => println!(
            "Unpaired here, so the phone can no longer approve anything. \
             The relay was not told ({error}); enroll again to reset it."
        ),
    }
    Ok(())
}

pub fn status(root: &Path, app: &AppConfig) -> Result<(), String> {
    let enrolled = std::fs::read_to_string(root.join(FILE))
        .ok()
        .and_then(|text| serde_json::from_str::<Enrolled>(&text).ok());
    match (&enrolled, app.remote_approval.enabled) {
        (Some(e), true) => println!("On. {} can approve through {}.", e.phone, e.relay_url),
        (Some(e), false) => println!("Off. {} is paired; set enabled = true to use it.", e.phone),
        (None, _) => println!("No phone is paired. Run: deskdive remote enroll"),
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn qr(link: &str) -> Result<String, String> {
    use qrcode::{QrCode, render::unicode::Dense1x2};
    let code = QrCode::new(link.as_bytes()).map_err(|e| e.to_string())?;
    Ok(code
        .render::<Dense1x2>()
        .dark_color(Dense1x2::Light)
        .light_color(Dense1x2::Dark)
        .quiet_zone(true)
        .build())
}

/// A card on the screen that only a real mouse click can answer.
#[cfg(windows)]
async fn confirm_here(phone: &str) -> Result<bool, String> {
    use crate::daemon::{AgentPermissionDecision, AgentPermissionRequest, JobRef};
    use crate::overlay::{
        HudContext, HudPresentation, OverlayEvent, PillState, Scene, TrustedPresentation,
    };
    use futures::StreamExt;
    let overlay = crate::overlay::platform_overlay().map_err(|e| e.to_string())?;
    if !overlay.supports_confirmation() {
        return Err("This screen cannot show a Confirm card".into());
    }
    let mut events = overlay.events();
    let card = TrustedPresentation::AgentPermission {
        presentation_id: 1,
        uplink_name: "Phone approval".into(),
        request: AgentPermissionRequest {
            job_ref: JobRef(uuid::Uuid::new_v4()),
            request_id: "enroll".into(),
            title: format!("Let {phone} approve some actions?"),
            allow_once: Some("allow".into()),
            reject_once: Some("reject".into()),
        },
    };
    let scene = Scene {
        revision: 1,
        bounds: crate::desktop::Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        },
        shapes: vec![],
        pill: PillState::Running,
    };
    let context = HudContext {
        presentation: HudPresentation::Trusted(card.clone()),
        ..Default::default()
    };
    overlay
        .present_trusted(scene, context, card.clone())
        .await
        .map_err(|e| e.to_string())?;
    println!("Click Allow on the card on your screen to finish.");
    let answer = tokio::time::timeout(Duration::from_secs(120), async {
        while let Some(Ok(event)) = events.next().await {
            if matches!(event, OverlayEvent::StopClicked) {
                return false;
            }
            if let Some(decision) = card.agent_decision(&event) {
                return matches!(decision, AgentPermissionDecision::AllowOnce { .. });
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    Ok(answer)
}

#[cfg(not(windows))]
async fn confirm_here(_phone: &str) -> Result<bool, String> {
    Err("Pairing a phone works on Windows only".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_loads_unless_on_paired_and_for_this_relay() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = AppConfig::default();
        app.remote_approval.relay_url = Some("https://approve.example.com".into());
        let enrolled = Enrolled {
            relay_url: "https://approve.example.com/".into(),
            device: "d".into(),
            phone: "Pixel".into(),
            passkey: Passkey {
                credential_id: "c".into(),
                public_key: "k".into(),
            },
        };
        std::fs::write(
            dir.path().join(FILE),
            serde_json::to_string(&enrolled).unwrap(),
        )
        .unwrap();
        // Off by default.
        assert!(load(dir.path(), &app).is_none());
        app.remote_approval.enabled = true;
        // No key stored.
        assert!(load(dir.path(), &app).is_none());
        let store = EnvFileStore::new(dir.path().join("env"));
        store
            .store(KEY_NAME, &SecretValue::new(URL_SAFE_NO_PAD.encode([1; 32])))
            .unwrap();
        assert!(load(dir.path(), &app).is_some());
        app.remote_approval.relay_url = Some("https://other.example.com".into());
        assert!(load(dir.path(), &app).is_none());
        assert!(
            qr("https://approve.example.com/#enroll.a.b.c")
                .unwrap()
                .lines()
                .count()
                > 10
        );
    }
}
