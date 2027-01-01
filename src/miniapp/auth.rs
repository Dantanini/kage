//! Who opened the page: verify Telegram's Mini App `initData`.
//!
//! Telegram hands a page a signed query string. The signature is
//! `HMAC_SHA256(secret, data_check_string)` in hex, where `secret` is
//! `HMAC_SHA256("WebAppData", bot_token)` and the data-check string is every
//! field except `hash`, decoded, sorted by key and joined as `key=value`
//! lines. Only somebody holding the bot token can produce it, so a valid
//! signature proves the `user` field came from Telegram.
//!
//! Telegram never expires `initData` by itself; [`Verifier::verify`] refuses
//! one older than the configured age, so a copied link stops working.

use std::collections::BTreeMap;

use ring::hmac;

/// Longest `initData` read. Telegram's are a few hundred bytes.
pub(crate) const MAX_INIT_DATA_BYTES: usize = 8 * 1024;

/// How far in the future an `auth_date` may be (clock skew).
pub(crate) const FUTURE_SKEW_SECS: i64 = 300;

/// Why a sign-in was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// No `initData` at all.
    Missing,
    /// Not a query string Telegram would have produced.
    Malformed,
    /// The signature does not match this bot's token.
    BadSignature,
    /// Signed longer ago than the configured age.
    Expired,
    /// Signed further in the future than clock skew explains.
    FromTheFuture,
}

/// Who Telegram says opened the page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SignedIn {
    pub(crate) user_id: i64,
    /// Their `@username` without the `@`, when they have one.
    pub(crate) username: Option<String>,
}

/// Checks signatures for one bot. Holds the derived secret, not the token.
pub(crate) struct Verifier {
    key: hmac::Key,
}

impl Verifier {
    pub(crate) fn from_bot_token(token: &str) -> Self {
        let outer = hmac::Key::new(hmac::HMAC_SHA256, b"WebAppData");
        let secret = hmac::sign(&outer, token.as_bytes());
        Self { key: hmac::Key::new(hmac::HMAC_SHA256, secret.as_ref()) }
    }

    /// The Telegram user `init_data` was signed for.
    ///
    /// The signature is checked before any field is interpreted.
    pub(crate) fn verify(&self, init_data: &str, now_unix: i64, max_age_secs: i64) -> Result<SignedIn, Refusal> {
        let init_data = init_data.trim();
        if init_data.is_empty() {
            return Err(Refusal::Missing);
        }
        if init_data.len() > MAX_INIT_DATA_BYTES {
            return Err(Refusal::Malformed);
        }
        let mut fields: BTreeMap<String, String> = BTreeMap::new();
        for pair in init_data.split('&') {
            let (key, value) = pair.split_once('=').ok_or(Refusal::Malformed)?;
            let key = form_decode(key).ok_or(Refusal::Malformed)?;
            let value = form_decode(value).ok_or(Refusal::Malformed)?;
            // A repeated field would let two readers disagree on its value.
            if fields.insert(key, value).is_some() {
                return Err(Refusal::Malformed);
            }
        }
        let hash = fields.remove("hash").ok_or(Refusal::Malformed)?;
        let tag = hex_decode(&hash).ok_or(Refusal::Malformed)?;
        let check = fields.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("\n");
        // Constant-time comparison.
        hmac::verify(&self.key, check.as_bytes(), &tag).map_err(|_| Refusal::BadSignature)?;

        let signed_at: i64 = fields.get("auth_date").and_then(|v| v.parse().ok()).ok_or(Refusal::Malformed)?;
        if signed_at - now_unix > FUTURE_SKEW_SECS {
            return Err(Refusal::FromTheFuture);
        }
        if now_unix - signed_at > max_age_secs {
            return Err(Refusal::Expired);
        }
        let user = fields
            .get("user")
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            .ok_or(Refusal::Malformed)?;
        let user_id = user
            .get("id")
            .and_then(serde_json::Value::as_i64)
            .filter(|id| *id > 0)
            .ok_or(Refusal::Malformed)?;
        let username = user
            .get("username")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string);
        Ok(SignedIn { user_id, username })
    }
}

/// Decode one `application/x-www-form-urlencoded` component (`+` is a space,
/// `%XX` a byte). `None` for a bad escape or bytes that are not UTF-8.
fn form_decode(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' => {
                let hi = hex_value(*bytes.get(i + 1)?)?;
                let lo = hex_value(*bytes.get(i + 2)?)?;
                out.push(hi << 4 | lo);
                i += 2;
            }
            other => out.push(other),
        }
        i += 1;
    }
    String::from_utf8(out).ok()
}

fn hex_value(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        b'A'..=b'F' => Some(digit - b'A' + 10),
        _ => None,
    }
}

fn hex_decode(raw: &str) -> Option<Vec<u8>> {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() % 2 != 0 {
        return None;
    }
    bytes.chunks(2).map(|pair| Some(hex_value(pair[0])? << 4 | hex_value(pair[1])?)).collect()
}

/// Build a signed `initData` the way Telegram does — for tests only.
#[cfg(test)]
pub(crate) fn sign_for_tests(token: &str, fields: &[(&str, &str)]) -> String {
    let mut sorted: Vec<(&str, &str)> = fields.to_vec();
    sorted.sort();
    let check = sorted.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("\n");
    let outer = hmac::Key::new(hmac::HMAC_SHA256, b"WebAppData");
    let secret = hmac::sign(&outer, token.as_bytes());
    let tag = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, secret.as_ref()), check.as_bytes());
    let hash: String = tag.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    let encode = |raw: &str| -> String {
        raw.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
                other => format!("%{other:02X}"),
            })
            .collect()
    };
    let mut out: Vec<String> = fields.iter().map(|(k, v)| format!("{}={}", encode(k), encode(v))).collect();
    out.push(format!("hash={hash}"));
    out.join("&")
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "123456:TEST-TOKEN";
    /// Signed outside this code (Python's `hmac`), so the check does not
    /// only agree with its own test helper.
    const KNOWN: &str = "auth_date=1766480000&query_id=AAF-test&user=%7B%22id%22%3A50%2C%22first_name%22%3A%22Op%22%2C%22language_code%22%3A%22zh-hant%22%7D&hash=36e60797aac466ad91605496f296f9d825a6148a97bffa00ab415d9dc6deedaf";
    const SIGNED_AT: i64 = 1_766_480_000;
    const DAY: i64 = 24 * 3600;

    fn verifier() -> Verifier {
        Verifier::from_bot_token(TOKEN)
    }

    /// Just the user id of a verification.
    fn id(outcome: Result<SignedIn, Refusal>) -> Result<i64, Refusal> {
        outcome.map(|signed| signed.user_id)
    }

    #[test]
    fn the_signed_username_comes_through() {
        let with = sign_for_tests(TOKEN, &[("auth_date", "1766480000"), ("user", r#"{"id":50,"username":"Op_Name"}"#)]);
        let signed = verifier().verify(&with, SIGNED_AT, DAY).unwrap();
        assert_eq!(signed, SignedIn { user_id: 50, username: Some("Op_Name".into()) });
        for user in [r#"{"id":50}"#, r#"{"id":50,"username":""}"#, r#"{"id":50,"username":7}"#] {
            let without = sign_for_tests(TOKEN, &[("auth_date", "1766480000"), ("user", user)]);
            assert_eq!(verifier().verify(&without, SIGNED_AT, DAY).unwrap().username, None, "{user}");
        }
    }

    #[test]
    fn a_signature_made_elsewhere_is_accepted() {
        assert_eq!(id(verifier().verify(KNOWN, SIGNED_AT + 60, DAY)), Ok(50));
    }

    #[test]
    fn another_bots_token_does_not_verify() {
        let other = Verifier::from_bot_token("654321:OTHER-TOKEN");
        assert_eq!(id(other.verify(KNOWN, SIGNED_AT + 60, DAY)), Err(Refusal::BadSignature));
    }

    #[test]
    fn a_changed_field_breaks_the_signature() {
        let forged = KNOWN.replace("%22id%22%3A50", "%22id%22%3A51");
        assert_ne!(forged, KNOWN);
        assert_eq!(id(verifier().verify(&forged, SIGNED_AT + 60, DAY)), Err(Refusal::BadSignature));
        let extra = format!("is_premium=true&{KNOWN}");
        assert_eq!(id(verifier().verify(&extra, SIGNED_AT + 60, DAY)), Err(Refusal::BadSignature));
    }

    #[test]
    fn an_old_sign_in_expires_and_a_future_one_is_refused() {
        assert_eq!(id(verifier().verify(KNOWN, SIGNED_AT + DAY, DAY)), Ok(50));
        assert_eq!(id(verifier().verify(KNOWN, SIGNED_AT + DAY + 1, DAY)), Err(Refusal::Expired));
        assert_eq!(id(verifier().verify(KNOWN, SIGNED_AT - FUTURE_SKEW_SECS, DAY)), Ok(50));
        assert_eq!(id(verifier().verify(KNOWN, SIGNED_AT - FUTURE_SKEW_SECS - 1, DAY)), Err(Refusal::FromTheFuture));
    }

    #[test]
    fn missing_and_malformed_data_are_told_apart() {
        let v = verifier();
        assert_eq!(id(v.verify("", 0, DAY)), Err(Refusal::Missing));
        assert_eq!(id(v.verify("   ", 0, DAY)), Err(Refusal::Missing));
        for bad in [
            "no-equals-sign",
            "auth_date=1&user=%7B%7D",                  // no hash
            "auth_date=1&hash=zz",                      // hash is not hex
            "auth_date=1&auth_date=2&hash=00",          // repeated field
            "user=%ZZ&hash=00",                         // bad escape
        ] {
            assert_eq!(id(v.verify(bad, 0, DAY)), Err(Refusal::Malformed), "{bad}");
        }
        let long = format!("a={}&hash=00", "x".repeat(MAX_INIT_DATA_BYTES));
        assert_eq!(id(v.verify(&long, 0, DAY)), Err(Refusal::Malformed));
    }

    #[test]
    fn a_valid_signature_without_a_usable_user_is_refused() {
        for user in [None, Some("not json"), Some("{}"), Some(r#"{"id":0}"#), Some(r#"{"id":"50"}"#)] {
            let mut fields = vec![("auth_date", "1766480000")];
            if let Some(user) = user {
                fields.push(("user", user));
            }
            let signed = sign_for_tests(TOKEN, &fields);
            assert_eq!(id(verifier().verify(&signed, SIGNED_AT, DAY)), Err(Refusal::Malformed), "{user:?}");
        }
        let no_date = sign_for_tests(TOKEN, &[("user", r#"{"id":50}"#)]);
        assert_eq!(id(verifier().verify(&no_date, SIGNED_AT, DAY)), Err(Refusal::Malformed));
    }

    #[test]
    fn the_test_helper_signs_like_telegram() {
        let user = r#"{"id":50,"first_name":"Op","language_code":"zh-hant"}"#;
        let signed = sign_for_tests(TOKEN, &[("auth_date", "1766480000"), ("query_id", "AAF-test"), ("user", user)]);
        assert_eq!(signed, KNOWN);
    }

    #[test]
    fn plus_and_percent_escapes_decode() {
        assert_eq!(form_decode("a+b%20c%E4%B8%AD").as_deref(), Some("a b c中"));
        assert_eq!(form_decode("%4"), None);
        assert_eq!(form_decode("%FF"), None, "not UTF-8");
    }
}
