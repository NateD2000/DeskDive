//! Messages the relay carries but cannot read or change. AES-256-GCM, because
//! browsers have it built in and so the phone page needs no crypto library.
use aes_gcm::{
    Aes256Gcm, KeyInit,
    aead::{Aead, Payload},
};

pub type Key = [u8; 32];
const NONCE: usize = 12;

/// Fresh random bytes from the operating system.
pub fn random<const N: usize>() -> Result<[u8; N], String> {
    let mut out = [0; N];
    getrandom::fill(&mut out).map_err(|e| e.to_string())?;
    Ok(out)
}

/// `purpose` and `device` are bound in, so a message cannot be played back as
/// another kind or for another phone.
fn context(purpose: &str, device: &str) -> Vec<u8> {
    format!("deskdive/1/{purpose}/{device}").into_bytes()
}

/// A random nonce, then the sealed text.
pub fn seal(key: &Key, purpose: &str, device: &str, message: &[u8]) -> Result<Vec<u8>, String> {
    let nonce = random::<NONCE>()?;
    let payload = Payload {
        msg: message,
        aad: &context(purpose, device),
    };
    let sealed = Aes256Gcm::new(&(*key).into())
        .encrypt(&nonce.into(), payload)
        .map_err(|_| "Could not seal the message")?;
    Ok([&nonce[..], &sealed].concat())
}

/// None when anything about the message is not as it was sealed.
pub fn open(key: &Key, purpose: &str, device: &str, sealed: &[u8]) -> Option<Vec<u8>> {
    let (nonce, sealed) = sealed.split_first_chunk::<NONCE>()?;
    let payload = Payload {
        msg: sealed,
        aad: &context(purpose, device),
    };
    Aes256Gcm::new(&(*key).into())
        .decrypt(&(*nonce).into(), payload)
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_same_message_opens() {
        let key = [7; 32];
        let sealed = seal(&key, "request", "phone", b"Click Send").unwrap();
        assert_eq!(
            open(&key, "request", "phone", &sealed).as_deref(),
            Some(&b"Click Send"[..])
        );
        assert_eq!(open(&[8; 32], "request", "phone", &sealed), None);
        assert_eq!(open(&key, "answer", "phone", &sealed), None);
        assert_eq!(open(&key, "request", "other", &sealed), None);
        assert_eq!(open(&key, "request", "phone", b"short"), None);
        for at in 0..sealed.len() {
            let mut changed = sealed.clone();
            changed[at] ^= 1;
            assert_eq!(open(&key, "request", "phone", &changed), None, "{at}");
        }
        assert_ne!(
            sealed,
            seal(&key, "request", "phone", b"Click Send").unwrap()
        );
    }
}
