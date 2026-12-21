//! Checks a passkey approval here, on this computer. The relay and the phone
//! page are not trusted to say that it was fine.
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use p256::{
    ecdsa::{Signature, VerifyingKey, signature::Verifier},
    pkcs8::DecodePublicKey,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

const USER_PRESENT: u8 = 0x01;
const USER_VERIFIED: u8 = 0x04;

/// The enrolled phone passkey. Both parts are public.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Passkey {
    /// base64url, as the browser gives it.
    pub credential_id: String,
    /// base64url of the SPKI form from `getPublicKey()`.
    pub public_key: String,
}

/// What `navigator.credentials.get` returned, in base64url.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assertion {
    pub credential_id: String,
    pub authenticator_data: String,
    pub client_data: String,
    pub signature: String,
}

#[derive(Deserialize)]
struct ClientData {
    #[serde(rename = "type")]
    kind: String,
    challenge: String,
    origin: String,
    #[serde(default, rename = "crossOrigin")]
    cross_origin: bool,
}

/// What the phone signs. It covers the exact sealed request, not just a number.
pub fn challenge(nonce: &[u8; 32], sealed_request: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(nonce);
    hash.update(Sha256::digest(sealed_request));
    hash.finalize().into()
}

/// One question the phone may answer once: checking an answer uses it up.
#[derive(Debug)]
pub struct Pending {
    pub review_id: u64,
    pub presentation_id: u64,
    challenge: [u8; 32],
}

/// Proof that the enrolled passkey approved this review. Only [`Pending::verify`]
/// makes one.
#[derive(Debug, PartialEq, Eq)]
pub struct VerifiedApproval {
    review_id: u64,
    presentation_id: u64,
}

impl VerifiedApproval {
    pub fn review_id(&self) -> u64 {
        self.review_id
    }

    pub fn presentation_id(&self) -> u64 {
        self.presentation_id
    }
}

impl Pending {
    pub fn new(review_id: u64, presentation_id: u64, challenge: [u8; 32]) -> Self {
        Self {
            review_id,
            presentation_id,
            challenge,
        }
    }

    /// `origin` is the relay's address. Any failure means no.
    pub fn verify(
        self,
        answer: &Assertion,
        passkey: &Passkey,
        origin: &Url,
    ) -> Result<VerifiedApproval, &'static str> {
        let bytes = |text: &str| URL_SAFE_NO_PAD.decode(text).map_err(|_| "bad encoding");
        if answer.credential_id != passkey.credential_id {
            return Err("another passkey");
        }
        let client_data = bytes(&answer.client_data)?;
        let client: ClientData =
            serde_json::from_slice(&client_data).map_err(|_| "bad client data")?;
        if client.kind != "webauthn.get" {
            return Err("not an approval");
        }
        if bytes(&client.challenge)? != self.challenge {
            return Err("another request");
        }
        if client.cross_origin || client.origin != origin.origin().ascii_serialization() {
            return Err("another page");
        }
        let host = origin.domain().ok_or("bad relay address")?;
        let data = bytes(&answer.authenticator_data)?;
        // The relying party's hash, one byte of flags, a four-byte counter.
        if data.len() < 37 || data[..32] != Sha256::digest(host)[..] {
            return Err("another site");
        }
        if data[32] & (USER_PRESENT | USER_VERIFIED) != USER_PRESENT | USER_VERIFIED {
            return Err("no face, finger or PIN check");
        }
        let key = VerifyingKey::from_public_key_der(&bytes(&passkey.public_key)?)
            .map_err(|_| "bad enrolled key")?;
        let signature =
            Signature::from_der(&bytes(&answer.signature)?).map_err(|_| "bad signature")?;
        let signed = [&data[..], &Sha256::digest(&client_data)[..]].concat();
        key.verify(&signed, &signature)
            .map_err(|_| "bad signature")?;
        // shortcut: the sign counter is ignored, because synced passkeys report 0.
        Ok(VerifiedApproval {
            review_id: self.review_id,
            presentation_id: self.presentation_id,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::{
        ecdsa::{SigningKey, signature::Signer},
        pkcs8::EncodePublicKey,
    };

    struct Phone(SigningKey);

    /// What the browser and the phone would put in one answer.
    #[derive(Clone)]
    struct Parts {
        kind: &'static str,
        challenge: [u8; 32],
        origin: &'static str,
        cross: bool,
        host: &'static str,
        flags: u8,
    }

    const GOOD: Parts = Parts {
        kind: "webauthn.get",
        challenge: [9; 32],
        origin: "https://approve.example.com",
        cross: false,
        host: "approve.example.com",
        flags: 0x1d,
    };

    impl Phone {
        fn new(seed: u8) -> Self {
            Self(SigningKey::from_slice(&[seed; 32]).unwrap())
        }

        fn passkey(&self) -> Passkey {
            let der = self.0.verifying_key().to_public_key_der().unwrap();
            Passkey {
                credential_id: "cred".into(),
                public_key: URL_SAFE_NO_PAD.encode(der.as_bytes()),
            }
        }

        fn sign(&self, parts: &Parts) -> Assertion {
            let client = serde_json::json!({
                "type": parts.kind,
                "challenge": URL_SAFE_NO_PAD.encode(parts.challenge),
                "origin": parts.origin,
                "crossOrigin": parts.cross,
            })
            .to_string();
            let mut data = Sha256::digest(parts.host).to_vec();
            data.push(parts.flags);
            data.extend([0; 4]);
            let signed = [&data[..], &Sha256::digest(&client)[..]].concat();
            let signature: Signature = self.0.sign(&signed);
            Assertion {
                credential_id: "cred".into(),
                authenticator_data: URL_SAFE_NO_PAD.encode(data),
                client_data: URL_SAFE_NO_PAD.encode(client),
                signature: URL_SAFE_NO_PAD.encode(signature.to_der()),
            }
        }
    }

    fn check(answer: &Assertion, passkey: &Passkey) -> Result<VerifiedApproval, &'static str> {
        let origin = Url::parse("https://approve.example.com").unwrap();
        Pending::new(3, 4, [9; 32]).verify(answer, passkey, &origin)
    }

    #[test]
    fn a_good_answer_approves_only_its_own_review() {
        let phone = Phone::new(1);
        let approval = check(&phone.sign(&GOOD), &phone.passkey()).unwrap();
        assert_eq!((approval.review_id(), approval.presentation_id()), (3, 4));
    }

    #[test]
    fn every_single_wrong_part_is_refused() {
        let phone = Phone::new(1);
        let passkey = phone.passkey();
        for (parts, why) in [
            (
                Parts {
                    kind: "webauthn.create",
                    ..GOOD
                },
                "not an approval",
            ),
            (
                Parts {
                    challenge: [8; 32],
                    ..GOOD
                },
                "another request",
            ),
            (
                Parts {
                    origin: "https://evil.example.com",
                    ..GOOD
                },
                "another page",
            ),
            (
                Parts {
                    origin: "http://approve.example.com",
                    ..GOOD
                },
                "another page",
            ),
            (
                Parts {
                    cross: true,
                    ..GOOD
                },
                "another page",
            ),
            (
                Parts {
                    host: "example.com",
                    ..GOOD
                },
                "another site",
            ),
            (
                Parts {
                    flags: 0x01,
                    ..GOOD
                },
                "no face, finger or PIN check",
            ),
            (
                Parts {
                    flags: 0x04,
                    ..GOOD
                },
                "no face, finger or PIN check",
            ),
        ] {
            assert_eq!(check(&phone.sign(&parts), &passkey), Err(why));
        }
        let good = phone.sign(&GOOD);
        assert_eq!(
            check(&Phone::new(2).sign(&GOOD), &passkey),
            Err("bad signature")
        );
        let other = Assertion {
            credential_id: "other".into(),
            ..good.clone()
        };
        assert_eq!(check(&other, &passkey), Err("another passkey"));
        // Signed parts that were changed afterwards.
        let mut data = URL_SAFE_NO_PAD.decode(&good.authenticator_data).unwrap();
        data[36] ^= 1;
        let changed = Assertion {
            authenticator_data: URL_SAFE_NO_PAD.encode(data),
            ..good.clone()
        };
        assert_eq!(check(&changed, &passkey), Err("bad signature"));
        for junk in ["", "!", "AAAA"] {
            for part in 0..3 {
                let mut bad = good.clone();
                *[
                    &mut bad.authenticator_data,
                    &mut bad.client_data,
                    &mut bad.signature,
                ][part] = junk.into();
                assert!(check(&bad, &passkey).is_err(), "{junk:?} {part}");
            }
        }
    }

    /// Made by Edge's built-in passkey tester running relay/e2e/page.mjs.
    #[test]
    fn a_real_browser_answer_passes() {
        let passkey = Passkey {
            credential_id: "iuXUlRwkCHZYXz92DbNuf7bXHPQQUMlmVWbDVYX8HbI".into(),
            public_key: "MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEfFk1-5OQFAjjkCR-yqYUpQ-FAIPtC54Co1iqPcDQ69AQhoJ9v7orZrVhZhlh2cOXYbNcnUUs99uA1_jD8Z1Rvw".into(),
        };
        let answer = Assertion {
            credential_id: passkey.credential_id.clone(),
            authenticator_data: "SZYN5YgOjGh0NBcPZHZgW4_krrmihjLHmVzzuoMdl2MFAAAAAg".into(),
            client_data: "eyJ0eXBlIjoid2ViYXV0aG4uZ2V0IiwiY2hhbGxlbmdlIjoiWUg2RzBwdEpqUlpFLUJVYVA0Y0JVS003d1UxY2MxU3VkcTdHUkRIVjFUSSIsIm9yaWdpbiI6Imh0dHA6Ly9sb2NhbGhvc3Q6NTMyMDIiLCJjcm9zc09yaWdpbiI6ZmFsc2V9".into(),
            signature: "MEUCIQDBuABfzXGasak1JScWnxzoc8ARzXrjmWK098FR0y72twIgGv2SiReinJz5YyjBs4aZNWCei4Rp3CDwole-1m4Z_U8".into(),
        };
        let challenge: [u8; 32] = URL_SAFE_NO_PAD
            .decode("YH6G0ptJjRZE-BUaP4cBUKM7wU1cc1Sudq7GRDHV1TI")
            .unwrap()
            .try_into()
            .unwrap();
        let origin = Url::parse("http://localhost:53202").unwrap();
        let check = |challenge| Pending::new(1, 1, challenge).verify(&answer, &passkey, &origin);
        assert!(check(challenge).is_ok());
        assert_eq!(check([0; 32]), Err("another request"));
    }

    /// The phone page's sealing and challenge, in relay/public/seal.js.
    #[test]
    fn the_phone_page_agrees() {
        let sealed = URL_SAFE_NO_PAD
            .decode("agP9jeFoK8g8ypUQX2h8DnHlZd-biSwqZSnocHEs5xKn19ykulABxXaUiNaRHVg-dij1")
            .unwrap();
        let opened = crate::remote::seal::open(&[7; 32], "request", "phone", &sealed);
        assert_eq!(opened.as_deref(), Some(&br#"{"action":"Click Send"}"#[..]));
        let expected = URL_SAFE_NO_PAD
            .decode("Y6YRdwXaEFQUtgHeBb7JH4iKyq4qfmqbCvBpKZMc0u0")
            .unwrap();
        assert_eq!(challenge(&[5; 32], &sealed)[..], expected[..]);
    }

    #[test]
    fn the_challenge_covers_the_request() {
        let one = challenge(&[1; 32], b"Click Send");
        assert_eq!(one, challenge(&[1; 32], b"Click Send"));
        assert_ne!(one, challenge(&[1; 32], b"Click Delete"));
        assert_ne!(one, challenge(&[2; 32], b"Click Send"));
    }
}
