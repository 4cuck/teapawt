//! Anonymized numeric account numbers, order IDs, session tokens, and API keys.

use data_encoding::HEXLOWER;
use ring::{
   digest,
   rand::{
      SecureRandom as _,
      SystemRandom,
   },
};

pub const ACCOUNT_NUMBER_DIGITS: usize = 16;

fn random<const N: usize>() -> [u8; N] {
   let mut bytes = [0_u8; N];
   SystemRandom::new()
      .fill(&mut bytes)
      .expect("the system random source failed");
   bytes
}

pub fn order_id() -> String {
   format!("acc_{}", HEXLOWER.encode(&random::<8>()))
}

#[must_use]
pub fn valid_order_id(id: &str) -> bool {
   id.strip_prefix("acc_")
      .is_some_and(|rest| rest.len() == 16 && rest.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

/// 256 random bits, hex. Session cookies and order claims.
pub fn token() -> String {
   HEXLOWER.encode(&random::<32>())
}

#[must_use]
pub fn valid_token(token: &str) -> bool {
   token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Shop API key (`sak_` + 64 hex digits). Stored hashed in PostgreSQL.
pub fn api_key() -> String {
   format!("sak_{}", HEXLOWER.encode(&random::<32>()))
}

#[must_use]
pub fn valid_api_key(key: &str) -> bool {
   let key = key.trim();
   let Some((prefix, rest)) = key.split_at_checked(4) else {
      return false;
   };
   prefix.eq_ignore_ascii_case("sak_")
      && rest.len() == 64
      && rest.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[must_use]
pub fn canonical_api_key(key: &str) -> Option<String> {
   valid_api_key(key).then(|| key.trim().to_ascii_lowercase())
}

#[must_use]
pub fn api_key_label(key: &str) -> Option<String> {
   let key = canonical_api_key(key)?;
   Some(key.chars().take(12).collect())
}

#[must_use]
pub fn valid_key_label(label: &str) -> bool {
   let Some(rest) = label.strip_prefix("sak_") else {
      return false;
   };
   rest.len() == 8 && rest.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// SHA-256 hex digest stored in PostgreSQL instead of raw account numbers or tokens.
#[must_use]
pub fn digest(raw: &str) -> String {
   HEXLOWER.encode(digest::digest(&digest::SHA256, raw.as_bytes()).as_ref())
}

/// Generate a random 16-digit anonymized account number (`[1-9][0-9]{15}`).
pub fn account_number() -> String {
   let mut out = String::with_capacity(ACCOUNT_NUMBER_DIGITS);
   while out.len() < ACCOUNT_NUMBER_DIGITS {
      for byte in random::<32>() {
         if out.is_empty() {
            // Unbiased 1..=9 for first digit (252 = 28 * 9).
            if byte < 252 {
               let digit = b'1' + (byte % 9);
               out.push(char::from(digit));
            }
         } else if out.len() < ACCOUNT_NUMBER_DIGITS {
            // Unbiased 0..=9 (250 = 25 * 10).
            if byte < 250 {
               let digit = b'0' + (byte % 10);
               out.push(char::from(digit));
            }
         }
      }
   }
   out
}

/// Normalize a user-entered account number (stripping spaces and hyphens).
/// Returns `Some(16 digits)` if valid.
#[must_use]
pub fn normalize_account_number(raw: &str) -> Option<String> {
   let clean: String = raw
      .chars()
      .filter(|c| !c.is_ascii_whitespace() && *c != '-')
      .collect();
   (clean.len() == ACCOUNT_NUMBER_DIGITS && clean.bytes().all(|b| b.is_ascii_digit()))
      .then_some(clean)
}

/// Group digits in blocks of 4 for readable display (`1234 5678 9012 3456`).
#[must_use]
pub fn format_account_number(digits: &str) -> String {
   let mut out = String::with_capacity(digits.len() + 3);
   for (idx, ch) in digits.chars().enumerate() {
      if idx > 0 && idx % 4 == 0 {
         out.push(' ');
      }
      out.push(ch);
   }
   out
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn account_numbers_are_16_digits_and_roundtrip_normalization() {
      for _ in 0..32 {
         let num = account_number();
         assert_eq!(num.len(), 16);
         assert!(num.bytes().all(|b| b.is_ascii_digit()));
         assert!(!num.starts_with('0'));

         let grouped = format_account_number(&num);
         assert_eq!(grouped.len(), 19);
         assert_eq!(normalize_account_number(&grouped), Some(num.clone()));
         let dashed = grouped.replace(' ', "-");
         assert_eq!(normalize_account_number(&dashed), Some(num));
      }
      assert_eq!(normalize_account_number("1234"), None);
      assert_eq!(normalize_account_number("1234 5678 9012 345a"), None);
   }

   #[test]
   fn order_ids_tokens_and_api_keys_validate() {
      let id = order_id();
      assert!(valid_order_id(&id));
      assert!(!valid_order_id("pas_0123456789abcdef"));

      let tok = token();
      assert!(valid_token(&tok));
      assert!(!valid_token("short"));

      let key = api_key();
      assert!(valid_api_key(&key));
      let lbl = api_key_label(&key).unwrap();
      assert!(valid_key_label(&lbl));
   }
}
