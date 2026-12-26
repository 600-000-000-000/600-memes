//! NIP-98 HTTP auth: verifies a signed kind-27235 Nostr event passed as
//! `Authorization: Nostr <base64(event json)>`.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use k256::schnorr::{Signature, VerifyingKey};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::ApiError;

const NIP98_KIND: i64 = 27235;
const MAX_CLOCK_SKEW_SECS: i64 = 60;
/// Upper bound on remembered event ids (only members' accepted events count).
const MAX_SEEN_EVENTS: usize = 10_000;

/// Ids of accepted events, kept in memory until their timestamp leaves the
/// clock-skew window, so that each signed event works only once.
#[derive(Default)]
pub struct SeenEvents(Mutex<HashMap<String, i64>>);

impl SeenEvents {
    /// Marks `id` as used, refusing it if it already was. `clock` is read under
    /// the lock, so an id cannot be dropped and then accepted again by a
    /// request that checked its timestamp a moment earlier.
    fn consume(
        &self,
        id: &str,
        created_at: i64,
        clock: impl FnOnce() -> i64,
    ) -> Result<(), ApiError> {
        let mut seen = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let now = clock();
        seen.retain(|_, expires_at| *expires_at >= now);

        // The last second at which the timestamp check still accepts the event.
        let expires_at = created_at.saturating_add(MAX_CLOCK_SKEW_SECS);
        if expires_at < now {
            return Err(unauthorized("Event timestamp expired (>60s)"));
        }
        if seen.contains_key(id) {
            return Err(unauthorized("Auth event already used"));
        }
        // Fail closed: evicting a live id would make it replayable.
        if seen.len() >= MAX_SEEN_EVENTS {
            return Err(ApiError::new(503, "Too many requests, try again shortly"));
        }
        seen.insert(id.to_owned(), expires_at);
        Ok(())
    }
}

struct Event {
    id: String,
    created_at: i64,
    pubkey: String,
    tags: Value,
}

fn unauthorized(msg: &str) -> ApiError {
    ApiError::new(401, msg)
}

/// NIP-01 event id: sha256 of `[0,pubkey,created_at,kind,tags,content]`
/// serialized compactly without ASCII escaping (matches serde_json's output).
fn compute_event_id(obj: &serde_json::Map<String, Value>) -> String {
    let arr = Value::Array(vec![
        Value::from(0),
        obj["pubkey"].clone(),
        obj["created_at"].clone(),
        obj["kind"].clone(),
        obj["tags"].clone(),
        obj["content"].clone(),
    ]);
    let serialized = serde_json::to_string(&arr).expect("serializing a Value cannot fail");
    hex::encode(Sha256::digest(serialized.as_bytes()))
}

fn verify_schnorr(pubkey_hex: &str, sig_hex: &str, msg_hex: &str) -> bool {
    let (Ok(pk), Ok(sig), Ok(msg)) = (
        hex::decode(pubkey_hex),
        hex::decode(sig_hex),
        hex::decode(msg_hex),
    ) else {
        return false;
    };
    let Ok(key) = VerifyingKey::from_slice(&pk) else {
        return false;
    };
    let Ok(sig) = Signature::try_from(sig.as_slice()) else {
        return false;
    };
    key.verify_raw(&msg, &sig).is_ok()
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn as_int(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64))
}

fn parse_and_verify(authorization: &str) -> Result<Event, ApiError> {
    let Some(b64) = authorization.strip_prefix("Nostr ") else {
        return Err(unauthorized("Missing Nostr auth header"));
    };

    let obj = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .ok_or_else(|| unauthorized("Invalid base64/JSON in auth header"))?;
    let Value::Object(obj) = obj else {
        return Err(unauthorized("Malformed Nostr event"));
    };

    const REQUIRED: [&str; 7] = [
        "id",
        "pubkey",
        "created_at",
        "kind",
        "tags",
        "content",
        "sig",
    ];
    if !REQUIRED.iter().all(|k| obj.contains_key(*k)) {
        return Err(unauthorized("Malformed Nostr event"));
    }

    let kind = as_int(&obj["kind"]);
    if kind != Some(NIP98_KIND) {
        return Err(unauthorized("Expected kind 27235 (NIP-98)"));
    }

    let created_at =
        as_int(&obj["created_at"]).ok_or_else(|| unauthorized("Malformed Nostr event"))?;
    if (now_secs() - created_at).abs() > MAX_CLOCK_SKEW_SECS {
        return Err(unauthorized("Event timestamp expired (>60s)"));
    }

    let (Some(id), Some(pubkey), Some(sig)) = (
        obj["id"].as_str(),
        obj["pubkey"].as_str(),
        obj["sig"].as_str(),
    ) else {
        return Err(unauthorized("Malformed Nostr event"));
    };

    if id != compute_event_id(&obj) {
        return Err(unauthorized("Event ID mismatch"));
    }

    if !verify_schnorr(pubkey, sig, id) {
        return Err(unauthorized("Invalid Nostr signature"));
    }

    Ok(Event {
        id: id.to_owned(),
        created_at,
        pubkey: pubkey.to_owned(),
        tags: obj["tags"].clone(),
    })
}

/// First two elements of each tag with at least two string entries; later tags win.
fn tag_map(tags: &Value) -> HashMap<String, String> {
    tags.as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| {
            let t = t.as_array()?;
            if t.len() < 2 {
                return None;
            }
            Some((t[0].as_str()?.to_owned(), t[1].as_str()?.to_owned()))
        })
        .collect()
}

fn check_common(
    authorization: &str,
    expected_url: &str,
    method: &str,
) -> Result<(Event, HashMap<String, String>), ApiError> {
    let event = parse_and_verify(authorization)?;
    let tags = tag_map(&event.tags);

    if tags.get("u").map(String::as_str) != Some(expected_url) {
        return Err(unauthorized("URL mismatch in auth event"));
    }
    if tags.get("method").map(|m| m.to_uppercase()).as_deref() != Some(method) {
        return Err(unauthorized("Method mismatch in auth event"));
    }
    Ok((event, tags))
}

fn member_pubkey(event: &Event, members: &HashSet<String>) -> Result<String, ApiError> {
    let pubkey = event.pubkey.to_lowercase();
    if !members.contains(&pubkey) {
        return Err(ApiError::new(403, "Not a 600.wtf member"));
    }
    Ok(pubkey)
}

/// Validates a NIP-98 upload: URL, POST method, payload hash, membership and
/// first use.
pub fn validate_upload(
    authorization: &str,
    expected_url: &str,
    file_bytes: &[u8],
    members: &HashSet<String>,
    seen: &SeenEvents,
) -> Result<String, ApiError> {
    let (event, tags) = check_common(authorization, expected_url, "POST")?;
    let file_sha256 = hex::encode(Sha256::digest(file_bytes));
    if tags.get("payload") != Some(&file_sha256) {
        return Err(unauthorized("Payload SHA256 mismatch"));
    }
    let pubkey = member_pubkey(&event, members)?;
    seen.consume(&event.id, event.created_at, now_secs)?;
    Ok(pubkey)
}

/// Validates a NIP-98 delete: URL, DELETE method, membership and first use.
pub fn validate_delete(
    authorization: &str,
    expected_url: &str,
    members: &HashSet<String>,
    seen: &SeenEvents,
) -> Result<String, ApiError> {
    let (event, _) = check_common(authorization, expected_url, "DELETE")?;
    let pubkey = member_pubkey(&event, members)?;
    seen.consume(&event.id, event.created_at, now_secs)?;
    Ok(pubkey)
}

/// Signs real NIP-98 events for tests.
#[cfg(test)]
pub(crate) mod test_util {
    use super::*;
    use k256::schnorr::SigningKey;

    /// Returns `(Authorization header value, hex pubkey)`.
    pub(crate) fn signed_auth(key: &SigningKey, tags: Value, created_at: i64) -> (String, String) {
        let pubkey = hex::encode(key.verifying_key().to_bytes());
        let mut obj = serde_json::Map::new();
        obj.insert("pubkey".into(), pubkey.clone().into());
        obj.insert("created_at".into(), created_at.into());
        obj.insert("kind".into(), NIP98_KIND.into());
        obj.insert("tags".into(), tags);
        obj.insert("content".into(), "".into());
        let id = compute_event_id(&obj);
        let sig = key
            .sign_raw(&hex::decode(&id).unwrap(), &[0u8; 32])
            .unwrap();
        obj.insert("id".into(), id.into());
        obj.insert("sig".into(), hex::encode(sig.to_bytes()).into());
        let json = serde_json::to_string(&Value::Object(obj)).unwrap();
        (
            format!(
                "Nostr {}",
                base64::engine::general_purpose::STANDARD.encode(json)
            ),
            pubkey,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::test_util::signed_auth;
    use super::*;
    use k256::schnorr::SigningKey;

    fn key() -> SigningKey {
        SigningKey::from_bytes(&[7u8; 32].into()).unwrap()
    }

    #[test]
    fn event_id_matches_nip01_reference() {
        // Unicode must not be escaped; control chars must be.
        let mut obj = serde_json::Map::new();
        obj.insert("pubkey".into(), "ab".into());
        obj.insert("created_at".into(), 1.into());
        obj.insert("kind".into(), 1.into());
        obj.insert("tags".into(), serde_json::json!([["t", "ü"]]));
        obj.insert("content".into(), "a\n\"ü\u{1}".into());
        let expected = hex::encode(Sha256::digest(
            "[0,\"ab\",1,1,[[\"t\",\"ü\"]],\"a\\n\\\"ü\\u0001\"]".as_bytes(),
        ));
        assert_eq!(compute_event_id(&obj), expected);
    }

    #[test]
    fn upload_ok_and_failures() {
        let k = key();
        let url = "http://localhost:8000/api/upload";
        let body = b"hello";
        let payload = hex::encode(Sha256::digest(body));
        let tags = serde_json::json!([["u", url], ["method", "post"], ["payload", payload]]);
        let (auth, pk) = signed_auth(&k, tags.clone(), now_secs());
        let members: HashSet<String> = [pk.clone()].into();
        let seen = SeenEvents::default();

        assert_eq!(
            validate_upload(&auth, url, body, &members, &seen).unwrap(),
            pk
        );
        assert_eq!(
            validate_upload(&auth, url, b"other", &members, &seen)
                .unwrap_err()
                .detail,
            "Payload SHA256 mismatch"
        );
        assert_eq!(
            validate_upload(&auth, "http://x/api/upload", body, &members, &seen)
                .unwrap_err()
                .detail,
            "URL mismatch in auth event"
        );
        assert_eq!(
            validate_upload(&auth, url, body, &HashSet::new(), &seen)
                .unwrap_err()
                .status,
            403
        );
        assert_eq!(
            validate_delete(&auth, url, &members, &seen)
                .unwrap_err()
                .detail,
            "Method mismatch in auth event"
        );

        let (old, _) = signed_auth(&k, tags, now_secs() - 120);
        assert_eq!(
            validate_upload(&old, url, body, &members, &seen)
                .unwrap_err()
                .detail,
            "Event timestamp expired (>60s)"
        );

        // Tamper with signature.
        let raw = base64::engine::general_purpose::STANDARD
            .decode(&auth[6..])
            .unwrap();
        let mut v: Value = serde_json::from_slice(&raw).unwrap();
        let sig = v["sig"].as_str().unwrap().to_owned();
        let flipped = match sig.strip_prefix('0') {
            Some(rest) => format!("1{rest}"),
            None => format!("0{}", &sig[1..]),
        };
        v["sig"] = flipped.into();
        let bad = format!(
            "Nostr {}",
            base64::engine::general_purpose::STANDARD.encode(v.to_string())
        );
        assert_eq!(
            validate_upload(&bad, url, body, &members, &seen)
                .unwrap_err()
                .detail,
            "Invalid Nostr signature"
        );

        assert_eq!(
            validate_upload("Bearer x", url, body, &members, &seen)
                .unwrap_err()
                .detail,
            "Missing Nostr auth header"
        );
    }

    #[test]
    fn upload_header_works_once() {
        let url = "http://localhost:8000/api/upload";
        let body = b"hello";
        let payload = hex::encode(Sha256::digest(body));
        let tags = serde_json::json!([["u", url], ["method", "POST"], ["payload", payload]]);
        let (auth, pk) = signed_auth(&key(), tags, now_secs());
        let members: HashSet<String> = [pk].into();
        let seen = SeenEvents::default();

        // A rejected request does not use up the event.
        assert!(validate_upload(&auth, url, b"other", &members, &seen).is_err());
        assert!(validate_upload(&auth, url, body, &HashSet::new(), &seen).is_err());

        assert!(validate_upload(&auth, url, body, &members, &seen).is_ok());
        let err = validate_upload(&auth, url, body, &members, &seen).unwrap_err();
        assert_eq!(
            (err.status, err.detail.as_str()),
            (401, "Auth event already used")
        );
    }

    #[test]
    fn delete_header_works_once() {
        let url = "http://localhost:8000/api/memes/a.png";
        let tags = serde_json::json!([["u", url], ["method", "DELETE"]]);
        let (auth, pk) = signed_auth(&key(), tags, now_secs());
        let members: HashSet<String> = [pk].into();
        let seen = SeenEvents::default();

        assert!(validate_delete(&auth, url, &members, &seen).is_ok());
        let err = validate_delete(&auth, url, &members, &seen).unwrap_err();
        assert_eq!(
            (err.status, err.detail.as_str()),
            (401, "Auth event already used")
        );
    }

    #[test]
    fn seen_ids_are_dropped_after_the_skew_window() {
        let seen = SeenEvents::default();
        let len = || seen.0.lock().unwrap().len();
        let last = 1000 + MAX_CLOCK_SKEW_SECS;

        seen.consume("a", 1000, || 1000).unwrap();
        assert_eq!(
            seen.consume("a", 1000, || last).unwrap_err().detail,
            "Auth event already used"
        );
        assert_eq!(len(), 1);

        // Past the window the id is forgotten, and the event is still refused.
        assert_eq!(
            seen.consume("a", 1000, || last + 1).unwrap_err().detail,
            "Event timestamp expired (>60s)"
        );
        assert_eq!(len(), 0);

        // An event dated in the future is remembered for as long as it is valid.
        seen.consume("b", last, || 1000).unwrap();
        assert!(
            seen.consume("b", last, || last + MAX_CLOCK_SKEW_SECS)
                .is_err()
        );
        assert_eq!(len(), 1);
    }

    #[test]
    fn seen_ids_are_bounded() {
        let seen = SeenEvents::default();
        for i in 0..MAX_SEEN_EVENTS {
            seen.consume(&i.to_string(), 1000, || 1000).unwrap();
        }
        assert_eq!(seen.consume("new", 1000, || 1000).unwrap_err().status, 503);
        // Live ids are not evicted to make room.
        assert_eq!(seen.consume("0", 1000, || 1000).unwrap_err().status, 401);
        // Expiry frees the space again.
        seen.consume("new", 2000, || 2000).unwrap();
    }
}
