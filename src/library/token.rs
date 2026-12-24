//! Tokens in media addresses, since `<audio>` and `<img>` cannot send headers.
//! They only open media, expire within a day and end with the session.

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use super::hex;

/// Devices get the same token for this long, so that their caches keep working.
const PERIOD: i64 = 12 * 60 * 60;

fn sign(secret: &str, session: &str, expires: i64) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("any length works");
    mac.update(format!("media.{session}.{expires}").as_bytes());
    mac
}

/// Returns a token valid for 12 to 24 hours, and when it expires.
pub fn create(secret: &str, session: &str, now: i64) -> (String, i64) {
    let expires = (now / PERIOD + 2) * PERIOD;
    let signature = hex(&sign(secret, session, expires).finalize().into_bytes());
    (format!("{session}.{expires}.{signature}"), expires)
}

/// Returns the session a valid token belongs to.
pub fn verify<'a>(secret: &str, token: &'a str, now: i64) -> Option<&'a str> {
    let mut parts = token.split('.');
    let (session, expires, signature) = (parts.next()?, parts.next()?, parts.next()?);
    let expires: i64 = expires.parse().ok()?;
    let signature: Vec<u8> = (0..signature.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(signature.get(at..at + 2)?, 16).ok())
        .collect::<Option<_>>()?;
    let valid = sign(secret, session, expires)
        .verify_slice(&signature)
        .is_ok();
    (valid && expires > now && parts.next().is_none()).then_some(session)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_untouched_unexpired_tokens_verify() {
        let (token, expires) = create("secret", "session", 1_000_000);
        assert!(expires - 1_000_000 >= PERIOD);
        assert_eq!(create("secret", "session", 1_000_001).0, token);
        assert_eq!(verify("secret", &token, expires - 1), Some("session"));
        assert_eq!(verify("secret", &token, expires), None);
        assert_eq!(verify("other", &token, 0), None);
        for bad in [
            token.replace("session", "another"),
            token.replace(&expires.to_string(), &(expires + 1).to_string()),
            format!("{token}.x"),
            token[..token.len() - 2].into(),
            "session..é".into(),
            String::new(),
        ] {
            assert_eq!(verify("secret", &bad, 0), None, "{bad}");
        }
    }
}
