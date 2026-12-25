//! The key an Android phone enrols with X, as it is written down between runs,
//! and what an `x-attest-token` says of the key it was minted for.

use data_encoding::{
   BASE64,
   BASE64URL_NOPAD,
};
use p256::{
   SecretKey,
   pkcs8::{
      DecodePrivateKey as _,
      EncodePrivateKey as _,
      EncodePublicKey as _,
   },
};

/// Read a key from its PKCS#8, as base64 or PEM.
#[must_use]
pub fn read(text: &str) -> Option<SecretKey> {
   let base64: String = text
      .lines()
      .filter(|line| !line.starts_with("-----"))
      .flat_map(str::chars)
      .filter(|c| !c.is_whitespace())
      .collect();
   SecretKey::from_pkcs8_der(&BASE64.decode(base64.as_bytes()).ok()?).ok()
}

/// Write a key down as [`read`] takes it: PKCS#8, in base64.
#[must_use]
pub fn write(key: &SecretKey) -> Option<String> {
   Some(BASE64.encode(key.to_pkcs8_der().ok()?.as_bytes()))
}

/// What a token says of itself.
pub struct TokenFacts {
   pub account:     String,
   pub client_uuid: String,
   /// In unix seconds.
   pub expires_at:  i64,
   /// The enrolled key, as a base64 `SubjectPublicKeyInfo`.
   public_key:      String,
}

impl TokenFacts {
   /// Read the payload of `token`. Its signature is X's to check.
   #[must_use]
   pub fn read(token: &str) -> Option<Self> {
      let payload = token.split('.').nth(1)?.trim_end_matches('=');
      let payload = BASE64URL_NOPAD.decode(payload.as_bytes()).ok()?;
      let said: serde_json::Value = serde_json::from_slice(&payload).ok()?;
      let text = |name: &str| said.get(name)?.as_str().map(str::to_owned);
      let ends = said.get("expiresAt")?;
      let ends_ms = ends.as_i64().or_else(|| ends.as_str()?.parse().ok())?;
      Some(Self {
         account:     text("accountId")?,
         client_uuid: text("clientIdentifier")?,
         expires_at:  ends_ms / 1000,
         public_key:  text("publicKey")?,
      })
   }

   /// Whether the token was minted for `key`.
   #[must_use]
   pub fn names(&self, key: &SecretKey) -> bool {
      let Ok(spki) = key.public_key().to_public_key_der() else {
         return false;
      };
      BASE64
         .decode(self.public_key.as_bytes())
         .is_ok_and(|named| named == spki.as_bytes())
   }
}

/// A token as X words one, with no signature to speak of.
#[cfg(test)]
pub fn token_for(key: &SecretKey, account: &str, client_uuid: &str, expires_at: i64) -> String {
   let spki = key.public_key().to_public_key_der().unwrap();
   let payload = serde_json::json!({
      "accountId": account,
      "clientIdentifier": client_uuid,
      "publicKey": BASE64.encode(spki.as_bytes()),
      "expiresAt": (expires_at * 1000).to_string(),
   });
   format!("e30.{}.c2ln", BASE64URL_NOPAD.encode(payload.to_string().as_bytes()))
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn a_key_is_read_back_as_it_was_written() {
      let key = SecretKey::random(&mut rand_core::OsRng);
      let text = write(&key).unwrap();
      assert!(read(&text).unwrap() == key);
      let pem = format!("-----BEGIN PRIVATE KEY-----\n{text}\n-----END PRIVATE KEY-----\n");
      assert!(read(&pem).unwrap() == key);
      assert!(read("bm90IGEga2V5").is_none() && read("").is_none());

      // As the register tool, which is Node, writes one down.
      let node = "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgqZdqGUXaPv9SgXpiKpBOeNGUi0MNsPVC\
                      NIV1bQnGcqShRANCAATRtRFUQanm0gygpBOAVBgGkqUl9glq0gwT3v+QwTjZFpzJbvSs7LRR12RU5j/i\
                      vkLJfqQXICYcxsz/L4BJZAb2";
      let named = "MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAE0bURVEGp5tIMoKQTgFQYBpKlJfYJatIME97/kME42Rac\
                      yW70rOy0UddkVOY/4r5CyX6kFyAmHMbM/y+ASWQG9g==";
      let spki = read(node).unwrap().public_key().to_public_key_der().unwrap();
      assert_eq!(BASE64.encode(spki.as_bytes()), named);

      let facts = TokenFacts::read(&token_for(&key, "12", "uuid", 1_798_240_000)).unwrap();
      assert_eq!((facts.account.as_str(), facts.expires_at), ("12", 1_798_240_000));
      assert!(facts.names(&key));
      assert!(!facts.names(&SecretKey::random(&mut rand_core::OsRng)));
      assert!(TokenFacts::read("held.attest.token").is_none());
   }
}
