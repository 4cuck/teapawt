//! Android key attestation: minting X's `x-attest-token`.
//!
//! X's Android app proves it runs on a real phone with an `x-attest-token`
//! header. The token is an HS256 JWT **X mints itself**, so it cannot be forged
//! offline; it is obtained by the hardware-key attestation flow
//! ([`docs/ANDROID_ATTESTATION.md`]). This module is the pure part of that
//! flow: device profiles, keybox parsing, forging a keybox-signed leaf that
//! attests X's nonce, and signing the exchange client-data. The HTTP
//! orchestration (guest token, the three mutations, the per-account token
//! cache) lives in [`super::client`].
//!
//! The leaf is built by DER surgery: the `issuer` and `validity` are copied
//! from the keybox's own leaf certificate, the `subject` and the two extensions
//! (the attestation `KeyDescription` and `keyUsage`) are copied from a captured
//! template leaf with only the 36-byte attestation challenge swapped, and a
//! fresh P-256 key is attested and signed by the keybox key. The exchange
//! signature is a double hash: `SHA-256(client_data)` signed with
//! `SHA256withECDSA`, which the app does and X requires.

use data_encoding::{
   BASE64,
   HEXLOWER,
};
use p256::{
   SecretKey,
   ecdsa::{
      Signature,
      SigningKey,
      signature::Signer as _,
   },
   elliptic_curve::sec1::ToEncodedPoint as _,
};
use ring::digest;
use time::OffsetDateTime;

use crate::{
   attest_key,
   error::{
      Error,
      Result,
   },
};

/// A captured real attestation leaf whose `KeyDescription` (with
/// `attestationApplicationId = com.twitter.android`) and `keyUsage` are copied
/// into every forged leaf, the 36-byte challenge swapped for X's live nonce.
const TEMPLATE: &[u8] = include_bytes!("attestation_template.der");
/// The attestation challenge in [`TEMPLATE`], a 36-byte UUID, replaced in
/// place.
const TEMPLATE_CHALLENGE: &[u8] = b"05170838-2255-451c-bdbb-e7259df4dcb5";
/// `AlgorithmIdentifier` for `ecdsa-with-SHA256` (1.2.840.10045.4.3.2).
const SIGALG_ECDSA_SHA256: &[u8] = &[
   0x30, 0x0A, 0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02,
];

// ── Device profiles ───────────────────────────────────────────────────────

/// A phone brand an operator tags a keybox with. The brand drives the whole
/// device presentation of accounts that attest through that keybox: their
/// `user-agent`, `Build.MODEL`/`PRODUCT`, and the `deviceModel` inside the
/// attestation client-data, so a token minted from a OnePlus keybox presents
/// as a OnePlus device end to end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Brand {
   Google,
   Samsung,
   OnePlus,
   Xiaomi,
   Motorola,
   Nothing,
   Oppo,
   Realme,
   Vivo,
   Honor,
   Asus,
}

impl Brand {
   /// Every brand, for the admin dropdown.
   pub const ALL: [Self; 11] = [
      Self::Google,
      Self::Samsung,
      Self::OnePlus,
      Self::Xiaomi,
      Self::Motorola,
      Self::Nothing,
      Self::Oppo,
      Self::Realme,
      Self::Vivo,
      Self::Honor,
      Self::Asus,
   ];

   /// The wire value stored in the database and the admin form.
   #[must_use]
   pub const fn as_str(self) -> &'static str {
      match self {
         Self::Google => "google",
         Self::Samsung => "samsung",
         Self::OnePlus => "oneplus",
         Self::Xiaomi => "xiaomi",
         Self::Motorola => "motorola",
         Self::Nothing => "nothing",
         Self::Oppo => "oppo",
         Self::Realme => "realme",
         Self::Vivo => "vivo",
         Self::Honor => "honor",
         Self::Asus => "asus",
      }
   }

   /// The label shown in the admin panel.
   #[must_use]
   pub const fn label(self) -> &'static str {
      match self {
         Self::Google => "Google (Pixel)",
         Self::Samsung => "Samsung",
         Self::OnePlus => "OnePlus",
         Self::Xiaomi => "Xiaomi",
         Self::Motorola => "Motorola",
         Self::Nothing => "Nothing",
         Self::Oppo => "OPPO",
         Self::Realme => "realme",
         Self::Vivo => "vivo",
         Self::Honor => "HONOR",
         Self::Asus => "ASUS",
      }
   }

   /// Parse a wire value back to a brand.
   #[must_use]
   pub fn parse(value: &str) -> Option<Self> {
      Self::ALL.into_iter().find(|brand| brand.as_str() == value)
   }

   /// `Build.MANUFACTURER`, as the app puts it in the user agent.
   const fn manufacturer(self) -> &'static str {
      match self {
         Self::Google => "Google",
         Self::Samsung => "samsung",
         Self::OnePlus => "OnePlus",
         Self::Xiaomi => "Xiaomi",
         Self::Motorola => "motorola",
         Self::Nothing => "Nothing",
         Self::Oppo => "OPPO",
         Self::Realme => "realme",
         Self::Vivo => "vivo",
         Self::Honor => "HONOR",
         Self::Asus => "asus",
      }
   }

   /// `Build.BRAND`, as the app puts it in the user agent.
   const fn brand_tag(self) -> &'static str {
      match self {
         Self::Google => "google",
         Self::Samsung => "samsung",
         Self::OnePlus => "OnePlus",
         Self::Xiaomi => "Xiaomi",
         Self::Motorola => "motorola",
         Self::Nothing => "Nothing",
         Self::Oppo => "OPPO",
         Self::Realme => "realme",
         Self::Vivo => "vivo",
         Self::Honor => "HONOR",
         Self::Asus => "asus",
      }
   }

   /// `(Build.MODEL, Build.PRODUCT)` for a handful of current models of the
   /// brand. X echoes `deviceModel` into the token but does not check it, so
   /// these only need to be internally consistent and plausible.
   const fn models(self) -> &'static [(&'static str, &'static str)] {
      match self {
         Self::Google => {
            &[
               ("Pixel 8", "shiba"),
               ("Pixel 8 Pro", "husky"),
               ("Pixel 8a", "akita"),
               ("Pixel 9", "tokay"),
               ("Pixel 9 Pro", "caiman"),
               ("Pixel 9 Pro XL", "komodo"),
               ("Pixel 9a", "tegu"),
            ]
         },
         Self::Samsung => {
            &[
               ("SM-S928U", "e3qsqw"),
               ("SM-S926U", "e2qsqw"),
               ("SM-S921U", "e1qsqw"),
               ("SM-A556U", "a55xsqw"),
            ]
         },
         Self::OnePlus => {
            &[
               ("CPH2581", "OP594DL1"),
               ("CPH2609", "OP5955L1"),
               ("PJD110", "PJD110"),
            ]
         },
         Self::Xiaomi => {
            &[
               ("23049PCD8G", "aurora"),
               ("2311DRK48G", "shennong"),
               ("24031PN0DC", "chenfeng"),
            ]
         },
         Self::Motorola => &[("motorola edge 50 pro", "rtwo"), ("moto g84 5G", "bangkk")],
         Self::Nothing => &[("A065", "Pong"), ("A142", "Pacman")],
         Self::Oppo => &[("CPH2611", "OP5958L1")],
         Self::Realme => &[("RMX3999", "RE58B2L1")],
         Self::Vivo => &[("V2359A", "vivo")],
         Self::Honor => &[("BVL-N49", "HNBVL-N49")],
         Self::Asus => &[("ASUS_AI2401_A", "WW_AI2401_A")],
      }
   }
}

/// The phone an account presents: one model of its keybox's brand, chosen by
/// the account id so it is stable across every call the account makes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
   pub brand:        Brand,
   pub manufacturer: &'static str,
   pub brand_tag:    &'static str,
   pub model:        &'static str,
   pub product:      &'static str,
}

impl Device {
   /// A model of `brand`, chosen by `session_id`.
   #[must_use]
   pub fn of(brand: Brand, session_id: i64) -> Self {
      let models = brand.models();
      let turn = session_id.unsigned_abs() % models.len() as u64;
      let (model, product) = models[usize::try_from(turn).unwrap_or_default()];
      Self {
         brand,
         manufacturer: brand.manufacturer(),
         brand_tag: brand.brand_tag(),
         model,
         product,
      }
   }

   /// The app's user agent for this device.
   #[must_use]
   pub fn user_agent(&self) -> String {
      let model = self.model.replace(' ', "+");
      let app = super::android::identity();
      format!(
         "TwitterAndroid/{} ({}) {model}/17 ({};{model};{};{};0;;1;2015)",
         app.version,
         app.build,
         self.manufacturer,
         self.brand_tag,
         self.product,
      )
   }

   /// What this device's client data says of it.
   #[must_use]
   pub fn presented(&self) -> Presented {
      Presented {
         model:        self.model.to_owned(),
         os_version:   format!("{}/17.", self.model),
         version_code: super::android::identity().version_code.to_string(),
      }
   }
}

/// The phone and app version the exchange's client data names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Presented {
   pub model:        String,
   /// As the app writes it, `<model>/<release>.`.
   pub os_version:   String,
   pub version_code: String,
}

// ── minimal DER ─────────────────────────────────────────────────────────────

/// `(tag, content_start, content_len)` of the TLV at `i`.
fn read_tl(b: &[u8], i: usize) -> Option<(u8, usize, usize)> {
   let tag = *b.get(i)?;
   let l0 = *b.get(i + 1)?;
   if l0 & 0x80 == 0 {
      Some((tag, i + 2, l0 as usize))
   } else {
      let n = (l0 & 0x7F) as usize;
      let mut len = 0usize;
      for k in 0..n {
         len = (len << 8) | *b.get(i + 2 + k)? as usize;
      }
      Some((tag, i + 2 + n, len))
   }
}

/// Full-TLV slices of the children of the SEQUENCE whose full bytes are `full`.
fn children(full: &[u8]) -> Option<Vec<&[u8]>> {
   let (_, cs, cl) = read_tl(full, 0)?;
   let (mut i, end, mut out) = (cs, cs.checked_add(cl)?, Vec::new());
   while i < end {
      let (_, s, l) = read_tl(full, i)?;
      let tlv_end = s.checked_add(l)?;
      out.push(full.get(i..tlv_end)?);
      i = tlv_end;
   }
   Some(out)
}

/// DER length bytes for `n`.
fn der_len(n: usize) -> Vec<u8> {
   if n < 0x80 {
      vec![n as u8]
   } else {
      let mut body = Vec::new();
      let mut v = n;
      while v > 0 {
         body.insert(0, (v & 0xFF) as u8);
         v >>= 8;
      }
      let mut out = vec![0x80 | body.len() as u8];
      out.extend(body);
      out
   }
}

/// A DER TLV: `tag || len || content`.
fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
   let mut out = vec![tag];
   out.extend(der_len(content.len()));
   out.extend(content);
   out
}

/// The `SubjectPublicKeyInfo` of a P-256 key from its 65-byte uncompressed
/// point.
fn p256_spki(point65: &[u8]) -> Vec<u8> {
   let alg = tlv(0x30, &[
      0x06, 0x07, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01, // id-ecPublicKey
      0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07, // prime256v1
   ]);
   let mut bits = vec![0x00];
   bits.extend(point65);
   let mut inner = alg;
   inner.extend(tlv(0x03, &bits));
   tlv(0x30, &inner)
}

// ── Keybox ──────────────────────────────────────────────────────────────────

/// A parsed Android attestation keybox: the device attestation key and its
/// Google-rooted certificate chain, with the soonest certificate expiry.
pub struct Keybox {
   /// The DER of every certificate in the chain, leaf (device key) first.
   certs:       Vec<Vec<u8>>,
   /// The keybox's attestation signing key (the leaf's private key).
   key:         SecretKey,
   /// The soonest `notAfter` across the chain, as a unix timestamp.
   pub expiry:  i64,
   /// The hex serial of every certificate, for the Google revocation check.
   pub serials: Vec<String>,
}

impl Keybox {
   /// Parse an `AndroidAttestation` keybox XML.
   pub fn parse(xml: &str) -> Result<Self> {
      let bad = |what: &str| Error::Internal(format!("keybox: {what}"));
      let certs = pem_blocks(xml, "CERTIFICATE");
      if certs.len() < 2 {
         return Err(bad("expected a certificate chain"));
      }
      let begin = "-----BEGIN EC PRIVATE KEY-----";
      let end = "-----END EC PRIVATE KEY-----";
      let start = xml.find(begin).ok_or_else(|| bad("no EC private key"))?;
      let body: String = xml
         .get(start + begin.len()..)
         .and_then(|rest| rest.split(end).next())
         .ok_or_else(|| bad("unterminated private key"))?
         .chars()
         .filter(|c| !c.is_whitespace())
         .collect();
      let der = BASE64
         .decode(body.as_bytes())
         .map_err(|_| bad("private key is not base64"))?;
      let key = SecretKey::from_sec1_der(&der).map_err(|_| bad("private key is not SEC1 P-256"))?;

      let mut expiry = i64::MAX;
      let mut serials = Vec::with_capacity(certs.len());
      for cert in &certs {
         let (serial, not_after) =
            cert_serial_and_expiry(cert).ok_or_else(|| bad("bad certificate"))?;
         expiry = expiry.min(not_after);
         serials.push(serial);
      }
      Ok(Self {
         certs,
         key,
         expiry,
         serials,
      })
   }

   /// A short, stable identifier for deduplicating keyboxes: the hex serial of
   /// the leaf (device) certificate.
   #[must_use]
   pub fn fingerprint(&self) -> String {
      self.serials.first().cloned().unwrap_or_default()
   }

   /// Forge a fresh P-256 key attested for `challenge`, and the variables for
   /// `VerifyAndroidAttestationKeysMutation`. `client_uuid` is the account's
   /// `x-client-uuid`; X binds the enrolled key to it.
   pub fn forge(&self, account: &str, challenge: &str, client_uuid: &str) -> Result<Forged> {
      if challenge.len() != TEMPLATE_CHALLENGE.len() {
         return Err(Error::Internal(
            "attestation challenge is not a UUID".into(),
         ));
      }
      let cert0 = self
         .certs
         .first()
         .ok_or_else(|| Error::Internal("keybox has no leaf".into()))?;
      let tbs0 = children(cert0)
         .and_then(|cert| children(cert.first()?))
         .ok_or_else(|| Error::Internal("keybox leaf is unreadable".into()))?;
      let issuer = *tbs0
         .get(5)
         .ok_or_else(|| Error::Internal("keybox leaf has no subject".into()))?;
      let validity = *tbs0
         .get(4)
         .ok_or_else(|| Error::Internal("keybox leaf has no validity".into()))?;
      let subject = template_subject()?;
      let extensions = template_extensions(challenge)?;

      let fresh = SecretKey::random(&mut rand_core::OsRng);
      let point = fresh.public_key().to_encoded_point(false);
      let spki = p256_spki(point.as_bytes());

      let mut serial = [0u8; 16];
      rand_core::RngCore::fill_bytes(&mut rand_core::OsRng, &mut serial);
      serial[0] = (serial[0] & 0x7F) | 0x01;

      let mut tbs = Vec::new();
      tbs.extend([0xA0, 0x03, 0x02, 0x01, 0x02]); // [0] EXPLICIT version 2
      tbs.extend(tlv(0x02, &serial));
      tbs.extend(SIGALG_ECDSA_SHA256);
      tbs.extend(issuer);
      tbs.extend(validity);
      tbs.extend(subject);
      tbs.extend(&spki);
      tbs.extend(extensions);
      let tbs = tlv(0x30, &tbs);

      let signature: Signature = SigningKey::from(&self.key).sign(&tbs);
      let mut leaf = tbs;
      leaf.extend(SIGALG_ECDSA_SHA256);
      let mut bits = vec![0x00];
      bits.extend(signature.to_der().as_bytes());
      leaf.extend(tlv(0x03, &bits));
      let leaf = tlv(0x30, &leaf);

      let chain = std::iter::once(leaf)
         .chain(self.certs.iter().cloned())
         .map(|der| BASE64.encode(&der))
         .collect::<Vec<_>>()
         .join(",");
      let key_id = Forged::key_id(client_uuid, account);
      let variables = object(&[
         ("certificate_chain_base64", &chain),
         ("attestation_public_key_base64", &BASE64.encode(&spki)),
         ("key_identifier", &BASE64.encode(key_id.as_bytes())),
         ("uuid", challenge),
      ]);
      Ok(Forged {
         fresh,
         key_id,
         variables,
      })
   }
}

/// A forged, not-yet-enrolled key and the enrolment variables.
pub struct Forged {
   fresh:         SecretKey,
   pub key_id:    String,
   /// The JSON string for `VerifyAndroidAttestationKeysMutation`'s `variables`.
   /// Empty for a key that was enrolled before and is held again.
   pub variables: String,
}

impl Forged {
   /// The name X knows an account's key by.
   #[must_use]
   pub fn key_id(client_uuid: &str, account: &str) -> String {
      format!("{client_uuid}-{account}")
   }

   /// A key X enrolled before, from its PKCS#8 as base64 or PEM.
   #[must_use]
   pub fn hold(private_key: &str, key_id: String) -> Option<Self> {
      Some(Self {
         fresh: attest_key::read(private_key)?,
         key_id,
         variables: String::new(),
      })
   }

   /// The key as [`Self::hold`] takes it.
   #[must_use]
   pub fn private_key(&self) -> Option<String> {
      attest_key::write(&self.fresh)
   }

   /// The `x-attest-signature` of a `POST` of `body`: the enrolled key's name,
   /// and its signature over the body, before it is compressed, with the
   /// double hash the client data has.
   #[must_use]
   pub fn signature_of(&self, body: &[u8]) -> String {
      let outer = digest::digest(&digest::SHA256, body);
      let signature: Signature = SigningKey::from(&self.fresh).sign(outer.as_ref());
      format!(
         "{}.{}",
         BASE64.encode(self.key_id.as_bytes()),
         BASE64.encode(signature.to_der().as_bytes())
      )
   }

   /// The variables for `ExchangeClientDataForAttestationTokenMutation` given
   /// a fresh exchange `nonce` and the phone the account presents, signed with
   /// the enrolled key (the double hash the app uses).
   #[must_use]
   pub fn exchange_variables(
      &self,
      account: &str,
      nonce: &str,
      client_uuid: &str,
      phone: &Presented,
   ) -> String {
      // The app serialises client_data compactly, with no space after ':' or
      // ',', keys in this order. The bytes are what the key signs, so the exact
      // form is load-bearing and matches the app byte for byte ([`object`]).
      // Decrypted `ExchangeClientData` captures (12.54.1 and 12.54.2,
      // 2026-12-24) show `{"userId":"…","nonce":"…",…}` with no whitespace; an
      // earlier note that it was Gson-spaced mistook X's returned JWT (which is
      // pretty-printed) for the app's own signed payload.
      let client_data = object(&[
         ("userId", account),
         ("nonce", nonce),
         ("versionNumber", &phone.version_code),
         ("osVersionNumber", &phone.os_version),
         ("osPlatform", "TwitterAndroid"),
         ("deviceModel", &phone.model),
         ("clientIdentifier", client_uuid),
      ]);
      // SHA256withECDSA over SHA-256(client_data): sign the digest, which the
      // signer hashes again.
      let outer = digest::digest(&digest::SHA256, client_data.as_bytes());
      let signature: Signature = SigningKey::from(&self.fresh).sign(outer.as_ref());
      object(&[
         ("client_data_base64", &BASE64.encode(client_data.as_bytes())),
         (
            "signed_client_data_hash_base64",
            &BASE64.encode(signature.to_der().as_bytes()),
         ),
         ("key_identifier", &BASE64.encode(self.key_id.as_bytes())),
      ])
   }
}

// ── helpers ─────────────────────────────────────────────────────────────────

/// Every base64 PEM block of `tag` in `xml`, decoded to DER.
fn pem_blocks(xml: &str, tag: &str) -> Vec<Vec<u8>> {
   let (begin, end) = (
      format!("-----BEGIN {tag}-----"),
      format!("-----END {tag}-----"),
   );
   let mut out = Vec::new();
   let mut rest = xml;
   while let Some(start) = rest.find(&begin) {
      let Some(after) = rest.get(start + begin.len()..) else {
         break;
      };
      let Some(block) = after.split(&end).next() else {
         break;
      };
      let body: String = block.chars().filter(|c| !c.is_whitespace()).collect();
      if let Ok(der) = BASE64.decode(body.as_bytes()) {
         out.push(der);
      }
      rest = after.get(block.len()..).unwrap_or("");
   }
   out
}

/// The `subject` TLV of [`TEMPLATE`] (`CN=Android Keystore Key`).
fn template_subject() -> Result<&'static [u8]> {
   children(TEMPLATE)
      .and_then(|cert| children(cert.first()?))
      .and_then(|tbs| tbs.get(5).copied())
      .ok_or_else(|| Error::Internal("attestation template is unreadable".into()))
}

/// The `[3]` extensions of [`TEMPLATE`] with the challenge swapped for
/// `challenge`.
fn template_extensions(challenge: &str) -> Result<Vec<u8>> {
   let unreadable = || Error::Internal("attestation template extensions unreadable".into());
   let holder = children(TEMPLATE)
      .and_then(|cert| children(cert.first()?))
      .and_then(|tbs| tbs.get(7).copied())
      .ok_or_else(unreadable)?;
   let (_, cs, cl) = read_tl(holder, 0).ok_or_else(unreadable)?;
   let inner = holder.get(cs..cs + cl).ok_or_else(unreadable)?;
   let mut seq = inner.to_vec();
   let pos = seq
      .windows(TEMPLATE_CHALLENGE.len())
      .position(|w| w == TEMPLATE_CHALLENGE)
      .ok_or_else(unreadable)?;
   seq[pos..pos + challenge.len()].copy_from_slice(challenge.as_bytes());
   Ok(tlv(0xA3, &seq))
}

/// The hex serial and `notAfter` (unix) of a DER certificate.
fn cert_serial_and_expiry(cert: &[u8]) -> Option<(String, i64)> {
   let tbs = children(children(cert)?.first()?)?;
   let serial = {
      let (_, cs, cl) = read_tl(tbs.get(1)?, 0)?;
      HEXLOWER.encode(tbs.get(1)?.get(cs..cs + cl)?)
   };
   // validity = SEQUENCE { notBefore Time, notAfter Time }
   let validity = children(tbs.get(4)?)?;
   let not_after = parse_asn1_time(validity.get(1)?)?;
   Some((serial.trim_start_matches('0').to_owned(), not_after))
}

/// A UTCTime (`0x17`) or GeneralizedTime (`0x18`) TLV as a unix timestamp.
fn parse_asn1_time(tlv_bytes: &[u8]) -> Option<i64> {
   let (tag, cs, cl) = read_tl(tlv_bytes, 0)?;
   let text = core::str::from_utf8(tlv_bytes.get(cs..cs + cl)?).ok()?;
   let digits = |range: core::ops::Range<usize>| text.get(range)?.parse::<i32>().ok();
   let (year, rest) = match tag {
      0x17 => {
         let yy = digits(0..2)?;
         (if yy >= 50 { 1900 + yy } else { 2000 + yy }, &text[2..])
      },
      0x18 => (digits(0..4)?, &text[4..]),
      _ => return None,
   };
   let m = rest.get(0..2)?.parse::<u8>().ok()?;
   let d = rest.get(2..4)?.parse::<u8>().ok()?;
   let hh = rest.get(4..6)?.parse::<u8>().ok()?;
   let mm = rest.get(6..8)?.parse::<u8>().ok()?;
   let ss = rest
      .get(8..10)
      .and_then(|s| s.parse::<u8>().ok())
      .unwrap_or(0);
   let month = time::Month::try_from(m).ok()?;
   let date = time::Date::from_calendar_date(year, month, d).ok()?;
   let datetime = date.with_hms(hh, mm, ss).ok()?;
   Some(datetime.assume_utc().unix_timestamp())
}

/// A compact JSON object with string values in the given order: no space after
/// `:` or `,`. The app writes both its GraphQL variables and the `client_data`
/// it signs this way, so the bytes match it exactly.
fn object(fields: &[(&str, &str)]) -> String {
   let mut out = String::from("{");
   for (place, (name, value)) in fields.iter().enumerate() {
      if place > 0 {
         out.push(',');
      }
      out.push('"');
      out.push_str(name);
      out.push_str("\":\"");
      out.push_str(value);
      out.push('"');
   }
   out.push('}');
   out
}

/// Whether a keybox is usable now: not past its soonest certificate expiry.
#[must_use]
pub fn is_live(expiry: i64) -> bool {
   OffsetDateTime::now_utc().unix_timestamp() < expiry
}

/// A throwaway keybox for tests: a fresh P-256 device key and a
/// four-certificate chain built with disposable keys, in the
/// `AndroidAttestation` XML shape the parser reads. No real device key is
/// committed — the chain does not root to Google, which the parse, forge and
/// sign tests do not check. The leaf serial is `0x11`, so
/// [`Keybox::fingerprint`] is `"11"`.
#[cfg(test)]
pub(crate) fn sample_keybox_xml() -> String {
   use p256::ecdsa::{
      Signature,
      SigningKey,
      signature::Signer as _,
   };

   // A distinguished name with one `commonName = cn`.
   fn name(cn: &str) -> Vec<u8> {
      let mut attribute = vec![0x06, 0x03, 0x55, 0x04, 0x03]; // OID 2.5.4.3
      attribute.extend(tlv(0x0C, cn.as_bytes()));
      tlv(0x30, &tlv(0x31, &tlv(0x30, &attribute)))
   }

   // notBefore 2020, notAfter 2045: live for the life of the repository.
   let validity = {
      let mut spans = tlv(0x17, b"200101000000Z");
      spans.extend(tlv(0x17, b"450101000000Z"));
      tlv(0x30, &spans)
   };

   let cert = |serial: u8, key: &SecretKey, issuer: &str, subject: &str| -> Vec<u8> {
      let point = key.public_key().to_encoded_point(false);
      let mut tbs = vec![0xA0, 0x03, 0x02, 0x01, 0x02]; // [0] version v3
      tbs.extend(tlv(0x02, &[serial]));
      tbs.extend(SIGALG_ECDSA_SHA256);
      tbs.extend(name(issuer));
      tbs.extend(&validity);
      tbs.extend(name(subject));
      tbs.extend(p256_spki(point.as_bytes()));
      tbs.extend(tlv(0xA3, &tlv(0x30, &[]))); // [3] extensions {}
      let tbs = tlv(0x30, &tbs);
      let signature: Signature = SigningKey::from(key).sign(&tbs);
      let mut der = tbs;
      der.extend(SIGALG_ECDSA_SHA256);
      let mut bits = vec![0x00];
      bits.extend(signature.to_der().as_bytes());
      der.extend(tlv(0x03, &bits));
      tlv(0x30, &der)
   };

   let device = SecretKey::random(&mut rand_core::OsRng);
   let ca = SecretKey::random(&mut rand_core::OsRng);
   // The leaf (device key) comes first, then three disposable CA certificates.
   let chain = [
      cert(
         0x11,
         &device,
         "Example Attestation CA",
         "Android Keystore Key",
      ),
      cert(
         0x22,
         &ca,
         "Example Attestation CA",
         "Example Attestation CA",
      ),
      cert(
         0x33,
         &ca,
         "Example Attestation Root",
         "Example Attestation CA",
      ),
      cert(
         0x44,
         &ca,
         "Example Attestation Root",
         "Example Attestation Root",
      ),
   ];

   // The parser strips whitespace, so the base64 body goes on one line.
   let pem = |tag: &str, der: &[u8]| {
      format!(
         "-----BEGIN {tag}-----\n{}\n-----END {tag}-----",
         BASE64.encode(der)
      )
   };
   let certificates = chain
      .iter()
      .map(|der| {
         format!(
            "        <Certificate format=\"pem\">\n{}\n        </Certificate>",
            pem("CERTIFICATE", der)
         )
      })
      .collect::<Vec<_>>()
      .join("\n");
   let key = pem(
      "EC PRIVATE KEY",
      device.to_sec1_der().expect("sample key to SEC1").as_ref(),
   );
   format!(
      "<?xml version=\"1.0\"?>\n<AndroidAttestation>\n  <NumberOfKeyboxes>1</NumberOfKeyboxes>\n  \
       <Keybox DeviceID=\"sample\">\n    <Key algorithm=\"ecdsa\">\n      <PrivateKey \
       format=\"pem\">\n{key}\n      </PrivateKey>\n      <CertificateChain>\n        \
       <NumberOfCertificates>4</NumberOfCertificates>\n{certificates}\n      \
       </CertificateChain>\n    </Key>\n  </Keybox>\n</AndroidAttestation>\n"
   )
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn a_keybox_parses_with_its_chain_key_and_expiry() {
      let keybox = Keybox::parse(&sample_keybox_xml()).unwrap();
      assert_eq!(keybox.certs.len(), 4);
      // The sample chain stays valid well past any time the test runs.
      assert!(is_live(keybox.expiry));
      assert!(keybox.expiry > 2_000_000_000, "{}", keybox.expiry);
      assert_eq!(keybox.fingerprint(), "11");
   }

   #[test]
   fn a_forged_leaf_attests_the_challenge_and_chains_to_the_keybox() {
      let keybox = Keybox::parse(&sample_keybox_xml()).unwrap();
      let challenge = "11111111-2222-4333-8444-555555555555";
      let forged = keybox
         .forge("2135", challenge, "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee")
         .unwrap();
      // The verify variables carry a 5-cert chain and the challenge as uuid.
      assert!(
         forged
            .variables
            .contains("\"uuid\":\"11111111-2222-4333-8444-555555555555\"")
      );
      let chain = forged
         .variables
         .split("certificate_chain_base64\":\"")
         .nth(1)
         .unwrap();
      let chain = chain.split('"').next().unwrap();
      assert_eq!(chain.split(',').count(), 5);
      // The leaf (first cert) carries the challenge inside its KeyDescription.
      let leaf = BASE64
         .decode(chain.split(',').next().unwrap().as_bytes())
         .unwrap();
      assert!(
         leaf
            .windows(challenge.len())
            .any(|w| w == challenge.as_bytes())
      );
      assert!(
         !leaf
            .windows(TEMPLATE_CHALLENGE.len())
            .any(|w| w == TEMPLATE_CHALLENGE)
      );
      assert_eq!(forged.key_id, "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee-2135");
   }

   #[test]
   fn the_exchange_signature_is_a_der_ecdsa_over_the_double_hash() {
      let keybox = Keybox::parse(&sample_keybox_xml()).unwrap();
      let forged = keybox
         .forge("2135", "11111111-2222-4333-8444-555555555555", "dev")
         .unwrap();
      let device = Device::of(Brand::OnePlus, 0);
      let vars = forged.exchange_variables(
         "2135",
         "99999999-8888-4777-8666-555555555555",
         "dev",
         &device.presented(),
      );
      // client_data echoes the OnePlus model and the exchange nonce.
      let cd_b64 = vars
         .split("client_data_base64\":\"")
         .nth(1)
         .unwrap()
         .split('"')
         .next()
         .unwrap();
      let cd = String::from_utf8(BASE64.decode(cd_b64.as_bytes()).unwrap()).unwrap();
      // client_data is compact (no whitespace), matching the decrypted app
      // ExchangeClientData captures, and echoes the account/device whatever
      // app version is in force (that part is checked where it is set).
      assert!(!cd.contains(' '), "client_data must carry no whitespace: {cd}");
      assert!(cd.starts_with(r#"{"userId":"2135","nonce":"99999999-8888-4777-8666-555555555555","versionNumber":""#), "{cd}");
      assert!(cd.contains(r#""osVersionNumber":"CPH2581/17.","osPlatform":"TwitterAndroid","deviceModel":"CPH2581","clientIdentifier":"dev"}"#), "{cd}");
      // The signature verifies against the fresh key over SHA-256(client_data).
      let sig_b64 = vars
         .split("signed_client_data_hash_base64\":\"")
         .nth(1)
         .unwrap()
         .split('"')
         .next()
         .unwrap();
      let sig_der = BASE64.decode(sig_b64.as_bytes()).unwrap();
      use p256::ecdsa::{
         VerifyingKey,
         signature::Verifier as _,
      };
      let vk = VerifyingKey::from(forged.fresh.public_key());
      let outer = digest::digest(&digest::SHA256, cd.as_bytes());
      let sig = Signature::from_der(&sig_der).unwrap();
      assert!(vk.verify(outer.as_ref(), &sig).is_ok());

      // A body is signed with the same key, which the signature names.
      let body = br#"{"variables":"{}"}"#;
      let signed = forged.signature_of(body);
      let (key, sig) = signed.split_once('.').unwrap();
      assert_eq!(BASE64.decode(key.as_bytes()).unwrap(), b"dev-2135");
      let sig = Signature::from_der(&BASE64.decode(sig.as_bytes()).unwrap()).unwrap();
      let outer = digest::digest(&digest::SHA256, body);
      assert!(vk.verify(outer.as_ref(), &sig).is_ok());
   }

   #[test]
   fn a_device_presents_its_brand_in_the_user_agent() {
      let device = Device::of(Brand::OnePlus, 0);
      assert_eq!(device.brand, Brand::OnePlus);
      let ua = device.user_agent();
      // The phone part is the brand's, whatever app version is in force.
      assert!(ua.starts_with("TwitterAndroid/"), "{ua}");
      assert!(ua.contains(" CPH2581/17 (OnePlus;CPH2581;OnePlus;OP594DL1;0;;1;2015)"), "{ua}");
      // Every brand yields a stable, parseable device.
      for brand in Brand::ALL {
         assert_eq!(Brand::parse(brand.as_str()), Some(brand));
         let one = Device::of(brand, 42);
         assert_eq!(one, Device::of(brand, 42));
         assert!(!one.user_agent().is_empty());
      }
   }
}
