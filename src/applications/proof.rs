//! RFC 9449 proofs for the managed gateway. A proof demonstrates key possession.
//! The caller must also match the thumbprint to the grant or pending login.
use anyhow::{anyhow, ensure, Context, Result};
use axum::http::{HeaderMap, Method, Uri};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use jsonwebtoken::{
    decode, get_current_timestamp, jwk::ThumbprintHash, Algorithm, DecodingKey, Validation,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
};

const MAX_AGE: u64 = 60;
const FUTURE_SKEW: u64 = 10;
// Covers the gateway's 256 requests/second plus a burst for the full window.
const MAX_REPLAYS: usize = 32_768;

// Parse the original JOSE header strictly. A general JWK decoder can silently
// drop private fields such as "d". Never follow key or certificate URLs.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Protected {
    typ: String,
    alg: String,
    jwk: PublicKey,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublicKey {
    kty: String,
    crv: String,
    x: String,
    y: String,
    alg: Option<String>,
    #[serde(rename = "use")]
    usage: Option<String>,
    key_ops: Option<Vec<String>>,
    // Optional metadata from WebCrypto and JOSE libraries is outside the thumbprint.
    #[serde(rename = "ext")]
    _ext: Option<bool>,
    #[serde(rename = "kid")]
    _kid: Option<String>,
}

#[derive(Deserialize)]
struct Claims {
    jti: String,
    htm: String,
    htu: String,
    iat: u64,
    ath: Option<String>,
}

/// All application requests pass through one manager. Keep only a fixed-size
/// digest of (key thumbprint, jti), and never evict a still-valid proof.
#[derive(Default)]
struct Replays {
    entries: HashMap<[u8; 32], u64>,
    last_sweep: u64,
}

impl Replays {
    fn accept(&mut self, id: [u8; 32], iat: u64, now: u64) -> Result<()> {
        let now = now.max(self.last_sweep);
        ensure!(
            iat >= now.saturating_sub(MAX_AGE) && iat <= now.saturating_add(FUTURE_SKEW),
            "DPoP proof outside its time window"
        );
        if self.last_sweep < now {
            self.entries.retain(|_, expires| *expires >= now);
            self.last_sweep = now;
        }
        ensure!(self.entries.len() < MAX_REPLAYS, "DPoP replay cache full");
        ensure!(!self.entries.contains_key(&id), "reused DPoP proof");
        self.entries.insert(id, iat.saturating_add(MAX_AGE));
        Ok(())
    }
}

/// The URL must be built from the configured public origin and the original
/// request path, before account routing or proxy rewriting.
pub(super) fn verify(
    headers: &HeaderMap,
    method: &Method,
    url: &str,
    access: Option<&str>,
) -> Result<String> {
    let mut values = headers.get_all("dpop").iter();
    let proof = values.next().context("missing DPoP proof")?.to_str()?;
    ensure!(
        values.next().is_none() && proof.len() <= 8192,
        "invalid DPoP header"
    );
    // JSON and signature errors must never echo the request into a log or response.
    verify_jwt(proof, method, url, access).map_err(|_| anyhow!("invalid DPoP proof"))
}

fn verify_jwt(proof: &str, method: &Method, url: &str, access: Option<&str>) -> Result<String> {
    let (encoded, _) = proof.split_once('.').context("missing proof header")?;
    let header: Protected = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(encoded)?)?;
    let key = header.jwk;
    ensure!(
        header.typ.eq_ignore_ascii_case("dpop+jwt")
            && header.alg == "ES256"
            && key.kty == "EC"
            && key.crv == "P-256"
            && key.alg.as_deref().is_none_or(|v| v == "ES256")
            && key.usage.as_deref().is_none_or(|v| v == "sig")
            && key.key_ops.as_deref().is_none_or(|v| v == ["verify"])
            && key.x.len() == 43
            && key.y.len() == 43,
        "expected an ES256 public proof key"
    );
    // Each 32-byte coordinate has 43 unpadded base64url characters. The
    // jsonwebtoken provider decodes them and validates the P-256 point.
    let public = DecodingKey::from_ec_components(&key.x, &key.y)?;
    let mut validation = Validation::new(Algorithm::ES256);
    validation.required_spec_claims.clear(); // DPoP uses iat for freshness. exp is optional.
    validation.leeway = 0;
    validation.validate_nbf = true;
    let token = decode::<Claims>(proof, &public, &validation)?;
    let claims = token.claims;
    let target = url.split(['?', '#']).next().unwrap_or_default();
    let uri: Uri = target.parse()?;
    ensure!(
        matches!(uri.scheme_str(), Some("https" | "http"))
            && uri.authority().is_some_and(|a| !a.as_str().contains('@'))
            && claims.htm == method.as_str()
            && claims.htu == target,
        "wrong proof target"
    );
    ensure!(
        (16..=128).contains(&claims.jti.len()) && claims.jti.bytes().all(|b| b.is_ascii_graphic()),
        "invalid proof identifier"
    );
    ensure!(
        access.is_none_or(|token| !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic())),
        "expected an ASCII access token"
    );
    let expected = access.map(|token| URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes())));
    ensure!(claims.ath == expected, "wrong access token hash");
    let thumbprint = token
        .header
        .jwk
        .context("missing proof key")?
        .thumbprint(ThumbprintHash::SHA256);
    let id = Sha256::new()
        .chain_update(&thumbprint)
        .chain_update(&claims.jti)
        .finalize();
    static REPLAYS: LazyLock<Mutex<Replays>> = LazyLock::new(Mutex::default);
    REPLAYS
        .lock()
        .map_err(|_| anyhow!("DPoP cache unavailable"))?
        .accept(id.into(), claims.iat, get_current_timestamp())?;
    Ok(thumbprint)
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::{signature::Signer, Signature, SigningKey};
    use serde_json::{json, Value};

    const URL: &str = "https://octogram.example/v1/chats";
    const ATH: &str = "ungWv48Bz-pBQUDeXa4iI7ADYaOWF3qctBD_YfIAFa0"; // SHA-256 of "abc"

    fn fixture() -> (SigningKey, Value, Value) {
        let key = SigningKey::random(&mut rand::rngs::OsRng);
        let point = key.verifying_key().to_encoded_point(false);
        let header = json!({
            "typ":"dpop+jwt", "alg":"ES256",
            "jwk":{"crv":"P-256","kty":"EC",
                "x":URL_SAFE_NO_PAD.encode(point.x().unwrap()),
                "y":URL_SAFE_NO_PAD.encode(point.y().unwrap())}
        });
        let claims = json!({
            "htm":"GET", "htu":URL, "iat":get_current_timestamp(), "jti":"-BwC3ESc6acc2lTc"
        });
        (key, header, claims)
    }

    // Sign raw JSON independently of the verifier, including malformed headers.
    fn signed(key: &SigningKey, header: &Value, claims: &Value) -> HeaderMap {
        let message = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header.to_string()),
            URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        let signature: Signature = key.sign(message.as_bytes());
        let jwt = format!("{message}.{}", URL_SAFE_NO_PAD.encode(signature.to_bytes()));
        let mut headers = HeaderMap::new();
        headers.insert("dpop", jwt.parse().unwrap());
        headers
    }

    #[test]
    fn binds_the_access_token_method_and_public_path() {
        let (key, mut header, mut claims) = fixture();
        let thumbprint = URL_SAFE_NO_PAD.encode(Sha256::digest(header["jwk"].to_string()));
        header["jwk"]["ext"] = json!(true);
        header["jwk"]["key_ops"] = json!(["verify"]);
        header["jwk"]["alg"] = json!("ES256");
        let missing = signed(&key, &header, &claims);
        assert!(verify(&missing, &Method::GET, URL, Some("abc")).is_err());
        claims["ath"] = json!(ATH);
        let h = signed(&key, &header, &claims);
        assert!(verify(&h, &Method::GET, URL, None).is_err());
        assert!(verify(&h, &Method::GET, URL, Some("different")).is_err());
        assert!(verify(&h, &Method::POST, URL, Some("abc")).is_err());
        assert!(verify(&h, &Method::GET, &format!("{URL}/1"), Some("abc")).is_err());
        assert!(verify(
            &h,
            &Method::GET,
            "https://other.example/v1/chats",
            Some("abc")
        )
        .is_err());
        assert_eq!(
            verify(&h, &Method::GET, &format!("{URL}?limit=10"), Some("abc")).unwrap(),
            thumbprint
        );
        assert!(verify(&h, &Method::GET, URL, Some("abc")).is_err());
    }

    #[test]
    fn rejects_nonpublic_or_ambiguous_proof_keys_and_wrong_signatures() {
        let (key, header, claims) = fixture();
        let other = SigningKey::random(&mut rand::rngs::OsRng);
        let invalid = |header: &Value| {
            assert!(verify(&signed(&key, header, &claims), &Method::GET, URL, None).is_err());
        };
        assert!(verify(&signed(&other, &header, &claims), &Method::GET, URL, None).is_err());
        for (field, value) in [
            ("typ", json!("JWT")),
            ("alg", json!("none")),
            ("alg", json!("HS256")),
            ("jwk", Value::Null),
            ("crit", json!(["b64"])),
            ("x5u", json!("https://keys.example")),
            ("jku", json!("https://keys.example")),
        ] {
            let mut changed = header.clone();
            changed[field] = value;
            invalid(&changed);
        }
        for (field, value) in [
            ("d", json!("private")),
            ("x5u", json!("https://keys.example")),
            ("crv", json!("P-384")),
            ("kty", json!("RSA")),
            ("x", json!("short")),
            ("y", json!(URL_SAFE_NO_PAD.encode([0; 32]))),
            ("use", json!("enc")),
            ("alg", json!("ES384")),
            ("key_ops", json!(["sign"])),
        ] {
            let mut changed = header.clone();
            changed["jwk"][field] = value;
            invalid(&changed);
        }
    }

    #[test]
    fn rejects_malformed_headers_and_invalid_or_missing_claims() {
        let (key, header, claims) = fixture();
        let mut h = HeaderMap::new();
        assert!(verify(&h, &Method::GET, URL, None).is_err());
        for text in ["invalid.jwt", "invalid.invalid.invalid", &"A".repeat(8193)] {
            h.insert("dpop", text.parse().unwrap());
            assert!(verify(&h, &Method::GET, URL, None).is_err());
        }
        let mut h = signed(&key, &header, &claims);
        h.append("DPoP", h["dpop"].clone());
        assert!(verify(&h, &Method::GET, URL, None).is_err());
        let mut relative = claims.clone();
        relative["htu"] = json!("/v1/chats");
        assert!(verify(
            &signed(&key, &header, &relative),
            &Method::GET,
            "/v1/chats",
            None
        )
        .is_err());
        for (field, value) in [
            ("jti", json!("")),
            ("jti", json!("contains a space")),
            ("jti", json!("x".repeat(129))),
            ("iat", json!(get_current_timestamp() - 61)),
            ("iat", json!(get_current_timestamp() + 300)),
            ("iat", json!(u64::MAX)),
            ("htu", json!(format!("{URL}?q=1"))),
            ("htu", json!(format!("{URL}#fragment"))),
            ("htm", json!("get")),
        ] {
            let mut changed = claims.clone();
            changed[field] = value;
            assert!(verify(&signed(&key, &header, &changed), &Method::GET, URL, None).is_err());
        }
        for field in ["iat", "htu", "htm", "jti"] {
            let mut changed = claims.clone();
            changed.as_object_mut().unwrap().remove(field);
            assert!(verify(&signed(&key, &header, &changed), &Method::GET, URL, None).is_err());
        }
    }

    #[test]
    fn concurrent_replay_is_atomic_and_scoped_to_the_key() {
        let (key, header, claims) = fixture();
        let h = signed(&key, &header, &claims);
        std::thread::scope(|scope| {
            let attempts: Vec<_> = (0..4)
                .map(|_| scope.spawn(|| verify(&h, &Method::GET, URL, None)))
                .collect();
            let accepted = attempts
                .into_iter()
                .map(|t| t.join().unwrap())
                .filter(Result::is_ok)
                .count();
            assert_eq!(accepted, 1);
        });
        let (other_key, other_header, _) = fixture();
        verify(
            &signed(&other_key, &other_header, &claims),
            &Method::GET,
            URL,
            None,
        )
        .unwrap();
        let mut next = claims;
        next["htm"] = json!("POST");
        assert!(verify(&signed(&key, &header, &next), &Method::POST, URL, None).is_err());
    }

    #[test]
    fn cache_fails_closed_until_the_last_valid_second_has_elapsed() {
        let mut cache = Replays::default();
        cache.accept([1; 32], 110, 100).unwrap();
        assert!(cache.accept([1; 32], 110, 170).is_err());
        assert!(cache.accept([2; 32], 181, 170).is_err());
        for index in 1..MAX_REPLAYS {
            let id = Sha256::digest(index.to_le_bytes()).into();
            cache.accept(id, 170, 170).unwrap();
        }
        assert!(cache.accept([3; 32], 170, 170).is_err());
        assert_eq!(cache.entries.len(), MAX_REPLAYS);
        cache.accept([3; 32], 171, 171).unwrap();
        assert!(!cache.entries.contains_key(&[1; 32]));
        assert!(cache.accept([1; 32], 110, 171).is_err());
    }
}
