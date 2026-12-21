//! Fork (phone approval): a review the phone may approve, end to end with the
//! real sealing and passkey checks and a relay held in memory.
#[path = "control_support.rs"]
pub mod support;

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use deskdive::{
    control::*,
    desktop::Primitive,
    models::{ModelBundle, NoopDecider},
    remote::{
        phone::{Phone, Relay},
        seal,
        verify::{Passkey, challenge},
    },
};
use futures::future::BoxFuture;
use p256::{
    ecdsa::{Signature, SigningKey, signature::Signer},
    pkcs8::EncodePublicKey,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use support::*;

const KEY: [u8; 32] = [7; 32];

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Approve,
    Deny,
    Silent,
}

/// Plays the relay and the phone, signing like a browser would.
struct FakePhone {
    signer: SigningKey,
    mode: Mutex<Mode>,
    sent: Mutex<Vec<Value>>,
    answers: Mutex<BTreeMap<String, String>>,
    cancelled: Mutex<Vec<String>>,
    last: Mutex<Option<(String, Vec<u8>, Value)>>,
}

impl FakePhone {
    fn new(mode: Mode) -> Arc<Self> {
        Arc::new(Self {
            signer: SigningKey::from_slice(&[3; 32]).unwrap(),
            mode: Mutex::new(mode),
            sent: Mutex::default(),
            answers: Mutex::default(),
            cancelled: Mutex::default(),
            last: Mutex::default(),
        })
    }

    fn reply(&self, sealed: &[u8], request: &Value) -> Value {
        if *self.mode.lock().unwrap() == Mode::Deny {
            return json!({"kind": "deny"});
        }
        let nonce: [u8; 32] = URL_SAFE_NO_PAD
            .decode(request["nonce"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap();
        let client = json!({
            "type": "webauthn.get",
            "challenge": URL_SAFE_NO_PAD.encode(challenge(&nonce, sealed)),
            "origin": "https://approve.example.com",
        })
        .to_string();
        let mut data = Sha256::digest("approve.example.com").to_vec();
        data.extend([0x05, 0, 0, 0, 0]);
        let signed = [&data[..], &Sha256::digest(&client)[..]].concat();
        let signature: Signature = self.signer.sign(&signed);
        json!({"kind": "approve", "assertion": {
            "credential_id": "cred",
            "authenticator_data": URL_SAFE_NO_PAD.encode(data),
            "client_data": URL_SAFE_NO_PAD.encode(client),
            "signature": URL_SAFE_NO_PAD.encode(signature.to_der()),
        }})
    }

    /// The phone answers the request it holds now.
    fn answer_last(&self) {
        let (id, sealed, request) = self.last.lock().unwrap().clone().unwrap();
        let reply = self.reply(&sealed, &request).to_string();
        let answer = seal::seal(&KEY, "answer", "device", reply.as_bytes()).unwrap();
        self.answers
            .lock()
            .unwrap()
            .insert(id, URL_SAFE_NO_PAD.encode(answer));
    }

    fn phone(self: &Arc<Self>) -> Arc<Phone> {
        let der = self.signer.verifying_key().to_public_key_der().unwrap();
        let passkey = Passkey {
            credential_id: "cred".into(),
            public_key: URL_SAFE_NO_PAD.encode(der.as_bytes()),
        };
        Arc::new(Phone::new(
            self.clone(),
            "https://approve.example.com".parse().unwrap(),
            "device".into(),
            KEY,
            passkey,
            Duration::from_secs(600),
            60,
            vec![],
        ))
    }
}

impl Relay for FakePhone {
    fn send(&self, id: String, sealed: String, _: u64) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let sealed = URL_SAFE_NO_PAD.decode(sealed).unwrap();
            let opened = seal::open(&KEY, "request", "device", &sealed).unwrap();
            let request: Value = serde_json::from_slice(&opened).unwrap();
            self.sent.lock().unwrap().push(request.clone());
            *self.last.lock().unwrap() = Some((id, sealed, request));
            if *self.mode.lock().unwrap() != Mode::Silent {
                self.answer_last();
            }
            Ok(())
        })
    }

    fn answer(&self, id: String) -> BoxFuture<'_, Result<Option<String>, String>> {
        Box::pin(async move { Ok(self.answers.lock().unwrap().remove(&id)) })
    }

    fn cancel(&self, id: String) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.cancelled.lock().unwrap().push(id);
            Ok(())
        })
    }
}

async fn start(io: &Arc<Harness>, phone: Arc<Phone>) -> ControlHandle {
    let config = ControlConfig {
        app_trust: Arc::new(BTreeMap::from([(
            "Editor".to_owned(),
            ExecutionMode::StepConfirm,
        )])),
        ..config()
    };
    ControlHandle::start_with_runtime(
        config,
        io.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: io.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
        ControlRuntime {
            phone: Some(phone),
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

fn key(chord: &[&str]) -> Update {
    Update::Ready(Action::Key {
        chord: chord.iter().map(|k| (*k).to_owned()).collect(),
    })
}

async fn review(control: &ControlHandle, update: Update) -> u64 {
    let status = control.status().await.unwrap();
    control.submit(envelope(&status), update).await.unwrap();
    let status = control.status().await.unwrap();
    assert_eq!(status.state, SessionState::Reviewing);
    status.review_id.unwrap()
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..80 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out waiting for {what}");
}

fn pressed(io: &Harness) -> usize {
    io.applied
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, p)| matches!(p, Primitive::Key { .. }))
        .count()
}

#[tokio::test]
async fn an_approval_from_the_phone_presses_the_key() {
    let io = Arc::new(Harness::default());
    let fake = FakePhone::new(Mode::Approve);
    let control = start(&io, fake.phone()).await;
    review(&control, key(&["Enter"])).await;
    let deadline = io.last_review().deadline;
    assert!(deadline > tokio::time::Instant::now() + Duration::from_secs(500));
    until("the key press", || pressed(&io) == 1).await;
    let sent = fake.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["action"], "Enter");
    assert_eq!(sent[0]["app"], "Editor");
    assert!(sent[0]["image"].is_string());
}

#[tokio::test]
async fn a_no_cancels_and_two_stop_asking() {
    let io = Arc::new(Harness::default());
    let fake = FakePhone::new(Mode::Deny);
    let phone = fake.phone();
    let control = start(&io, phone.clone()).await;
    for _ in 0..2 {
        review(&control, key(&["Enter"])).await;
        until("the no", || {
            matches!(io.scenes.lock().unwrap().last().map(|s| &s.pill), Some(p) if !matches!(p, deskdive::overlay::PillState::Reviewing(_)))
        })
        .await;
        control.status().await.unwrap();
        control.resume().await.unwrap();
    }
    assert_eq!(pressed(&io), 0);
    assert!(!phone.available());
    // The desk still works, and its Confirm lets the phone be asked again.
    let id = review(&control, key(&["Enter"])).await;
    assert_eq!(fake.sent.lock().unwrap().len(), 2);
    io.confirm(id);
    until("the key press", || pressed(&io) == 1).await;
    assert!(phone.available());
}

#[tokio::test]
async fn desk_only_actions_never_reach_the_phone() {
    let io = Arc::new(Harness::default());
    let fake = FakePhone::new(Mode::Approve);
    let control = start(&io, fake.phone()).await;
    review(&control, key(&["Shift", "Delete"])).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(fake.sent.lock().unwrap().is_empty());
    assert!(io.last_review().deadline < tokio::time::Instant::now() + Duration::from_secs(11));
}

#[tokio::test]
async fn confirming_at_the_desk_withdraws_the_request() {
    let io = Arc::new(Harness::default());
    let fake = FakePhone::new(Mode::Silent);
    let control = start(&io, fake.phone()).await;
    let id = review(&control, key(&["Enter"])).await;
    until("the request", || fake.sent.lock().unwrap().len() == 1).await;
    io.confirm(id);
    until("the key press", || pressed(&io) == 1).await;
    until("the withdrawal", || {
        fake.cancelled.lock().unwrap().len() == 1
    })
    .await;
}

#[tokio::test]
async fn a_changed_screen_asks_again_before_acting() {
    let io = Arc::new(Harness::default());
    let fake = FakePhone::new(Mode::Silent);
    let control = start(&io, fake.phone()).await;
    review(&control, key(&["Enter"])).await;
    until("the request", || fake.sent.lock().unwrap().len() == 1).await;
    // The screen changes, then the phone says yes to what it saw before.
    io.pixel.store(255, Ordering::Relaxed);
    *fake.mode.lock().unwrap() = Mode::Approve;
    fake.answer_last();
    until("the second request", || {
        fake.sent.lock().unwrap().len() == 2
    })
    .await;
    assert_eq!(pressed(&io), 0);
    let sent = fake.sent.lock().unwrap()[1].clone();
    assert_eq!(sent["note"], "The screen changed, so approve again.");
    // The phone approves the new screen, which has not changed since.
    until("the key press", || pressed(&io) == 1).await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
}
