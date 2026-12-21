//! Asks the enrolled phone about one review and checks its answer. The desk
//! Confirm keeps working throughout, and every failure here means no.
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use super::{
    seal::{self, Key},
    verify::{Assertion, Passkey, Pending, VerifiedApproval, challenge},
};

const POLL: Duration = Duration::from_secs(2);
const HOUR: Duration = Duration::from_secs(3600);
/// This many noes in a row and the phone is not asked again until someone
/// confirms at the desk.
const DENIALS: u32 = 2;

/// Carries sealed messages. Untrusted: it can lose or delay them, nothing else.
pub trait Relay: Send + Sync {
    /// `expires` is in milliseconds since 1970, for the relay to forget it by.
    fn send(&self, id: String, sealed: String, expires: u64) -> BoxFuture<'_, Result<(), String>>;
    /// None until the phone answers.
    fn answer(&self, id: String) -> BoxFuture<'_, Result<Option<String>, String>>;
    fn cancel(&self, id: String) -> BoxFuture<'_, Result<(), String>>;
}

/// The relay Worker, over HTTPS.
pub struct HttpRelay {
    client: reqwest::Client,
    origin: Url,
    token: String,
}

impl HttpRelay {
    pub fn new(origin: Url, token: String) -> Result<Self, String> {
        if !crate::net_allow::allowed(origin.host_str().unwrap_or_default()) {
            return Err("The phone relay is not in control.network_allowlist".into());
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            client,
            origin,
            token,
        })
    }

    async fn call(&self, path: &str, body: Option<Value>) -> Result<Option<Value>, String> {
        let url = self.origin.join(path).map_err(|e| e.to_string())?;
        let request = match body {
            Some(body) => self.client.post(url).json(&body),
            None => self.client.get(url),
        };
        // Errors leave out the URL, which could name the request.
        let response = request
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        match response.status().as_u16() {
            200 => response
                .json()
                .await
                .map(Some)
                .map_err(|e| e.without_url().to_string()),
            404 => Ok(None),
            status => Err(format!("The phone relay answered {status}")),
        }
    }

    /// Makes the phone that holds this token the only one. `phone` is the hash
    /// of its token, so the relay never holds the token itself.
    pub async fn enroll(&self, phone: &str) -> Result<(), String> {
        self.call("/v1/enroll", Some(json!({"phone": phone})))
            .await?
            .map(drop)
            .ok_or_else(|| "No relay at that address".into())
    }

    pub async fn revoke(&self) -> Result<(), String> {
        self.call("/v1/revoke", Some(json!({}))).await.map(drop)
    }
}

impl Relay for HttpRelay {
    fn send(&self, id: String, sealed: String, expires: u64) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let body = json!({"id": id, "sealed": sealed, "expires": expires});
            self.call("/v1/request", Some(body))
                .await?
                .map(drop)
                .ok_or_else(|| "No relay at that address".into())
        })
    }

    fn answer(&self, id: String) -> BoxFuture<'_, Result<Option<String>, String>> {
        Box::pin(async move {
            let answer = self.call(&format!("/v1/answer?id={id}"), None).await?;
            Ok(answer.and_then(|a| a["sealed"].as_str().map(str::to_owned)))
        })
    }

    fn cancel(&self, id: String) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.call("/v1/cancel", Some(json!({"id": id})))
                .await
                .map(drop)
        })
    }
}

/// What the phone shows.
pub struct Ask {
    pub review_id: u64,
    pub presentation_id: u64,
    pub action: String,
    pub app: String,
    pub note: Option<&'static str>,
    /// A JPEG of the part of the screen it will act on.
    pub image: Option<Vec<u8>>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Answer {
    Approved(VerifiedApproval),
    Denied,
    /// The relay could not be reached or the time ran out. The desk decides.
    Nothing,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase", tag = "kind")]
enum Reply {
    Approve { assertion: Assertion },
    Deny,
}

/// The enrolled phone.
pub struct Phone {
    relay: Arc<dyn Relay>,
    origin: Url,
    device: String,
    key: Key,
    passkey: Passkey,
    pub window: Duration,
    /// Apps, or title words, that always need the desk.
    pub local_only_apps: Vec<String>,
    per_hour: usize,
    asked: Mutex<VecDeque<Instant>>,
    denials: Mutex<u32>,
}

/// Withdraws the request from the phone unless it was answered.
struct Withdraw(Option<(Arc<dyn Relay>, String)>);

impl Drop for Withdraw {
    fn drop(&mut self) {
        if let Some((relay, id)) = self.0.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move {
                let _ = relay.cancel(id).await;
            });
        }
    }
}

impl Phone {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        relay: Arc<dyn Relay>,
        origin: Url,
        device: String,
        key: Key,
        passkey: Passkey,
        window: Duration,
        per_hour: u32,
        local_only_apps: Vec<String>,
    ) -> Self {
        Self {
            relay,
            origin,
            device,
            key,
            passkey,
            window,
            local_only_apps,
            per_hour: per_hour as usize,
            asked: Mutex::default(),
            denials: Mutex::default(),
        }
    }

    /// Whether the phone may be asked now.
    pub fn available(&self) -> bool {
        let mut asked = self.asked.lock().unwrap();
        while asked.front().is_some_and(|at| at.elapsed() >= HOUR) {
            asked.pop_front();
        }
        asked.len() < self.per_hour && *self.denials.lock().unwrap() < DENIALS
    }

    /// Someone confirmed at the desk, so the phone may be asked again.
    pub fn desk_confirmed(&self) {
        *self.denials.lock().unwrap() = 0;
    }

    /// Drop the returned future to withdraw the request.
    pub fn ask(self: &Arc<Self>, ask: Ask) -> BoxFuture<'static, Answer> {
        self.asked.lock().unwrap().push_back(Instant::now());
        let phone = self.clone();
        Box::pin(async move {
            let answer = phone.exchange(ask).await.unwrap_or_else(|error| {
                tracing::warn!("Phone approval: {error}");
                Answer::Nothing
            });
            let mut denials = phone.denials.lock().unwrap();
            match answer {
                Answer::Approved(_) => *denials = 0,
                Answer::Denied => *denials += 1,
                Answer::Nothing => {}
            }
            answer
        })
    }

    async fn exchange(&self, ask: Ask) -> Result<Answer, String> {
        let nonce = seal::random::<32>()?;
        let request = json!({
            "kind": "approve",
            "nonce": URL_SAFE_NO_PAD.encode(nonce),
            "action": ask.action,
            "app": ask.app,
            "note": ask.note,
            "image": ask.image.map(|image| URL_SAFE_NO_PAD.encode(image)),
        });
        let sealed = seal::seal(
            &self.key,
            "request",
            &self.device,
            request.to_string().as_bytes(),
        )?;
        let pending = Pending::new(
            ask.review_id,
            ask.presentation_id,
            challenge(&nonce, &sealed),
        );
        let Some(answer) = post(&self.relay, &self.key, &self.device, &sealed, self.window).await?
        else {
            return Ok(Answer::Nothing);
        };
        let checked = match serde_json::from_slice(&answer) {
            Ok(Reply::Approve { assertion }) => {
                pending.verify(&assertion, &self.passkey, &self.origin)
            }
            Ok(Reply::Deny) => Err("denied"),
            Err(_) => Err("bad answer"),
        };
        crate::audit::record(
            "phone_answer",
            json!({"review": ask.review_id, "result": checked.as_ref().err().unwrap_or(&"approved")}),
        );
        Ok(checked.map_or(Answer::Denied, Answer::Approved))
    }
}

/// Sends one sealed request and waits for its opened answer. None when the time
/// ran out; an answer that does not open comes back empty, which nothing accepts.
pub(super) async fn post(
    relay: &Arc<dyn Relay>,
    key: &Key,
    device: &str,
    sealed: &[u8],
    window: Duration,
) -> Result<Option<Vec<u8>>, String> {
    let id = URL_SAFE_NO_PAD.encode(seal::random::<16>()?);
    // Both clocks: one stops while the computer sleeps, the other can be set.
    let (started, until) = (Instant::now(), SystemTime::now() + window);
    let expires = until
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_millis() as u64;
    let mut withdraw = Withdraw(Some((relay.clone(), id.clone())));
    // A locked screen would fail the recheck, so keep it on while waiting.
    let _awake = Awake::hold();
    relay
        .send(id.clone(), URL_SAFE_NO_PAD.encode(sealed), expires)
        .await?;
    while started.elapsed() < window && SystemTime::now() < until {
        tokio::time::sleep(POLL).await;
        // One failed poll is not an answer.
        if let Ok(Some(answer)) = relay.answer(id.clone()).await {
            withdraw.0 = None;
            if started.elapsed() >= window || SystemTime::now() >= until {
                return Ok(None);
            }
            let opened = URL_SAFE_NO_PAD
                .decode(answer)
                .ok()
                .and_then(|answer| seal::open(key, "answer", device, &answer));
            return Ok(Some(opened.unwrap_or_default()));
        }
    }
    Ok(None)
}

/// Keeps the display on until dropped. Windows ties the request to a thread,
/// so one thread holds it.
struct Awake {
    _release: Option<std::sync::mpsc::Sender<()>>,
}

impl Awake {
    fn hold() -> Self {
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Power::{
                ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
            };
            let (tx, rx) = std::sync::mpsc::channel::<()>();
            let started = std::thread::Builder::new()
                .name("deskdive-awake".into())
                .spawn(move || {
                    // SAFETY: plain flags; the thread's request ends with the thread.
                    unsafe {
                        SetThreadExecutionState(
                            ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED,
                        );
                    }
                    let _ = rx.recv();
                    unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
                });
            Self {
                _release: started.ok().map(|_| tx),
            }
        }
        #[cfg(not(windows))]
        Self { _release: None }
    }
}
