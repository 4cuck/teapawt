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
   pkcs8::DecodePrivateKey as _,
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

   /// Parse a device brand or sub-brand family (e.g. `poco` / `redmi` -> `Xiaomi`).
   #[must_use]
   pub fn parse_family(value: &str) -> Option<Self> {
      let lower = value.trim().to_ascii_lowercase();
      Self::parse(&lower).or(match lower.as_str() {
         "poco" | "redmi" => Some(Self::Xiaomi),
         _ => None,
      })
   }

   /// Infer the phone brand from an `AndroidAttestation` keybox XML when the
   /// operator leaves selection on auto-detect. Looks at `DeviceID`, XML
   /// comments, and certificate subjects/issuers for explicit OEM hints, and
   /// otherwise picks a balanced Android brand deterministically from the leaf
   /// certificate serial.
   #[must_use]
   pub fn detect_from_xml(xml: &str) -> (Self, bool) {
      let lower = xml.to_ascii_lowercase();
      let explicit: &[(&str, Self)] = &[
         ("samsung", Self::Samsung),
         ("knox", Self::Samsung),
         ("xiaomi", Self::Xiaomi),
         ("poco", Self::Xiaomi),
         ("redmi", Self::Xiaomi),
         ("miui", Self::Xiaomi),
         ("oneplus", Self::OnePlus),
         ("oppo", Self::Oppo),
         ("realme", Self::Realme),
         ("motorola", Self::Motorola),
         ("nothing", Self::Nothing),
         ("vivo", Self::Vivo),
         ("iqoo", Self::Vivo),
         ("honor", Self::Honor),
         ("asus", Self::Asus),
         ("pixel", Self::Google),
      ];
      for (needle, brand) in explicit {
         if lower.contains(needle) {
            return (*brand, true);
         }
      }
      if let Ok(kb) = Keybox::parse(xml) {
         if let Some(detected) = kb.detect_brand_in_certs() {
            return (detected, true);
         }
         let fp = kb.fingerprint();
         let b = u8::from_str_radix(fp.get(..2).unwrap_or("00"), 16).unwrap_or(0);
         let choices = [Self::Google, Self::OnePlus, Self::Xiaomi, Self::Samsung];
         return (choices[(b as usize) % choices.len()], false);
      }
      (Self::Google, false)
   }

   /// Fast brand detection using an already-parsed [`Keybox`] (avoids re-parsing
   /// the PEM/DER certificate chain during large bulk imports).
   #[must_use]
   pub fn detect_from_parsed(kb: &Keybox, xml: &str) -> (Self, bool) {
      let lower = xml.to_ascii_lowercase();
      let explicit: &[(&str, Self)] = &[
         ("samsung", Self::Samsung),
         ("knox", Self::Samsung),
         ("xiaomi", Self::Xiaomi),
         ("poco", Self::Xiaomi),
         ("redmi", Self::Xiaomi),
         ("miui", Self::Xiaomi),
         ("oneplus", Self::OnePlus),
         ("oppo", Self::Oppo),
         ("realme", Self::Realme),
         ("motorola", Self::Motorola),
         ("nothing", Self::Nothing),
         ("vivo", Self::Vivo),
         ("iqoo", Self::Vivo),
         ("honor", Self::Honor),
         ("asus", Self::Asus),
         ("pixel", Self::Google),
      ];
      for (needle, brand) in explicit {
         if lower.contains(needle) {
            return (*brand, true);
         }
      }
      if let Some(detected) = kb.detect_brand_in_certs() {
         return (detected, true);
      }
      let fp = kb.fingerprint();
      let b = u8::from_str_radix(fp.get(..2).unwrap_or("00"), 16).unwrap_or(0);
      let choices = [Self::Google, Self::OnePlus, Self::Xiaomi, Self::Samsung];
      (choices[(b as usize) % choices.len()], false)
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
      let model = java_url_encode(self.model);
      let mfr = java_url_encode(self.manufacturer);
      let bt = java_url_encode(self.brand_tag);
      let prod = java_url_encode(self.product);
      let app = super::android::identity();
      format!(
         "TwitterAndroid/{} ({}) {model}/17 ({mfr};{model};{bt};{prod};0;;1;2015)",
         app.version,
         app.build,
      )
   }

   /// What this device's client data says of it.
   #[must_use]
   pub fn presented(&self) -> Presented {
      let model_enc = java_url_encode(self.model);
      Presented {
         model:        model_enc.clone(),
         os_version:   format!("{model_enc}/17."),
         version_code: super::android::identity().version_code.to_string(),
      }
   }
}

fn java_url_encode(s: &str) -> String {
   use std::fmt::Write as _;
   let mut out = String::with_capacity(s.len() + 8);
   for &b in s.as_bytes() {
      match b {
         b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-' | b'*' | b'_' => out.push(b as char),
         b' ' => out.push('+'),
         _ => {
            let _ = write!(out, "%{b:02X}");
         },
      }
   }
   out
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

/// Whether a keybox is a factory-provisioned hardware attestation chain (e.g.
/// TEE / Google Hardware Attestation Root `f92009e853b6b045`) or an ephemeral
/// Google Remote Key Provisioning (`Droid CA` / `Key Attestation CA1`) chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyboxKind {
   Hardware,
   Rkp,
}

impl KeyboxKind {
   #[must_use]
   pub const fn as_str(self) -> &'static str {
      match self {
         Self::Hardware => "hardware",
         Self::Rkp => "rkp",
      }
   }

   #[must_use]
   pub const fn label(self) -> &'static str {
      match self {
         Self::Hardware => "Hardware",
         Self::Rkp => "RKP",
      }
   }

   #[must_use]
   pub fn parse(raw: &str) -> Option<Self> {
      match raw.trim().to_ascii_lowercase().as_str() {
         "hardware" | "hw" | "factory" => Some(Self::Hardware),
         "rkp" | "remote" => Some(Self::Rkp),
         _ => None,
      }
   }
}

/// How autoreg picks a keybox for a signup attempt.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KeyboxMode {
   #[default]
   TargetBrand,
   Pinned,
   Any,
   /// Brand-agnostic: pick the best (freshest, least rate-limited) usable keybox
   /// from the whole pool regardless of its tagged brand. Android hardware key
   /// attestation roots at Google's shared hardware-attestation root, and the
   /// forged leaf's device properties come from the presented device profile,
   /// not the keybox's origin device — so any keybox attests for any brand.
   Universal,
   Off,
}

impl KeyboxMode {
   #[must_use]
   pub const fn as_str(self) -> &'static str {
      match self {
         Self::TargetBrand => "target_brand",
         Self::Pinned => "pinned",
         Self::Any => "any",
         Self::Universal => "universal",
         Self::Off => "off",
      }
   }

   #[must_use]
   pub fn parse(raw: &str) -> Self {
      match raw.trim().to_ascii_lowercase().as_str() {
         "pinned" | "pin" => Self::Pinned,
         "any" | "all" => Self::Any,
         "universal" | "brand_agnostic" | "any_brand" => Self::Universal,
         "off" | "none" | "disabled" => Self::Off,
         _ => Self::TargetBrand,
      }
   }
}

/// How autoreg prioritizes Hardware vs RKP keyboxes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KeyboxHardwareMode {
   #[default]
   PreferHardware,
   HardwareOnly,
   Any,
   RkpOnly,
}

impl KeyboxHardwareMode {
   #[must_use]
   pub const fn as_str(self) -> &'static str {
      match self {
         Self::PreferHardware => "prefer_hardware",
         Self::HardwareOnly => "hardware_only",
         Self::Any => "any",
         Self::RkpOnly => "rkp_only",
      }
   }

   #[must_use]
   pub fn parse(raw: &str) -> Self {
      match raw.trim().to_ascii_lowercase().as_str() {
         "hardware_only" | "hw_only" | "hardware" => Self::HardwareOnly,
         "rkp_only" | "rkp" => Self::RkpOnly,
         "any" | "both" => Self::Any,
         _ => Self::PreferHardware,
      }
   }
}

/// Outcome of a `VerifyAndroidAttestationKeysMutation` attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnrolOutcome {
   Accepted,
   Refused,
   RateLimited,
}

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
   /// Factory hardware keybox vs Google Remote Key Provisioning (RKP).
   pub kind:    KeyboxKind,
}

impl Keybox {
   /// Parse an `AndroidAttestation` keybox XML.
   ///
   /// Multi-algorithm hardware keyboxes carry both `<Key algorithm="ecdsa">`
   /// and `<Key algorithm="rsa">` blocks; only the ECDSA key and its
   /// certificate chain belong to the attestation chain we forge.
   pub fn parse(xml: &str) -> Result<Self> {
      let bad = |what: &str| Error::Internal(format!("keybox: {what}"));
      let section = ecdsa_key_section(xml).ok_or_else(|| bad("no ECDSA key section"))?;
      let certs = pem_blocks(section, "CERTIFICATE");
      if certs.len() < 2 {
         return Err(bad("expected a certificate chain"));
      }
      let key = parse_ec_private_key(section, &bad)?;

      let mut expiry = i64::MAX;
      let mut serials = Vec::with_capacity(certs.len());
      for cert in &certs {
         let (serial, not_after) =
            cert_serial_and_expiry(cert).ok_or_else(|| bad("bad certificate"))?;
         expiry = expiry.min(not_after);
         serials.push(serial);
      }
      let kind = detect_keybox_kind(&certs);
      Ok(Self {
         certs,
         key,
         expiry,
         serials,
         kind,
      })
   }

   /// A short, stable identifier for deduplicating keyboxes: the hex serial of
   /// the leaf (device) certificate.
   #[must_use]
   pub fn fingerprint(&self) -> String {
      self.serials.first().cloned().unwrap_or_default()
   }

   /// Inspect decoded DER certificate bytes (e.g., Google AttestationIdBrand or
   /// provisioning metadata) for an OEM brand identifier when the outer XML text
   /// does not mention it in plaintext.
   #[must_use]
   pub fn detect_brand_in_certs(&self) -> Option<Brand> {
      let needles: &[(&[u8], Brand)] = &[
         (b"samsung", Brand::Samsung),
         (b"xiaomi", Brand::Xiaomi),
         (b"redmi", Brand::Xiaomi),
         (b"poco", Brand::Xiaomi),
         (b"oneplus", Brand::OnePlus),
         (b"oppo", Brand::Oppo),
         (b"realme", Brand::Realme),
         (b"motorola", Brand::Motorola),
         (b"nothing", Brand::Nothing),
         (b"vivo", Brand::Vivo),
         (b"honor", Brand::Honor),
         (b"asus", Brand::Asus),
         (b"google", Brand::Google),
      ];
      // Check leaf first (skip Google issuer names by checking non-Google brands before Google,
      // and only match `google` when no OEM brand appeared in leaf extensions).
      if let Some(leaf) = self.certs.first() {
         let low: Vec<u8> = leaf.iter().map(u8::to_ascii_lowercase).collect();
         for (pat, brand) in needles {
            if *brand != Brand::Google && low.windows(pat.len()).any(|w| w == *pat) {
               return Some(*brand);
            }
         }
         if low.windows(b"pixel".len()).any(|w| w == b"pixel") {
            return Some(Brand::Google);
         }
      }
      None
   }

   /// Forge a fresh P-256 key attested for `challenge`, and the variables for
   /// `VerifyAndroidAttestationKeysMutation`. `client_uuid` is the account's
   /// `x-client-uuid`; X binds the enrolled key to it.
   pub fn forge(&self, account: &str, challenge: &str, client_uuid: &str) -> Result<Forged> {
      self.forge_for(account, challenge, client_uuid, None)
   }

   /// [`Self::forge`] with the hardware/OS/app fields of `device` patched into
   /// the template's `KeyDescription` extension so re-enrolment for an imported
   /// phone matches the device it was created on.
   pub fn forge_for(
      &self,
      account: &str,
      challenge: &str,
      client_uuid: &str,
      device: Option<&crate::types::SignupDevice>,
   ) -> Result<Forged> {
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
      let extensions = template_extensions(challenge, device)?;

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
      let client_data = client_data(account, nonce, client_uuid, phone);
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

/// Compact client data JSON in the exact field order X's attestation and Play
/// Integrity endpoints hash and verify (`userId`, `nonce`, `versionNumber`,
/// `osVersionNumber`, `osPlatform`, `deviceModel`, `clientIdentifier`).
#[must_use]
pub fn client_data(account: &str, nonce: &str, client_uuid: &str, phone: &Presented) -> String {
   object(&[
      ("userId", account),
      ("nonce", nonce),
      ("versionNumber", &phone.version_code),
      ("osVersionNumber", &phone.os_version),
      ("osPlatform", "TwitterAndroid"),
      ("deviceModel", &phone.model),
      ("clientIdentifier", client_uuid),
   ])
}

// ── helpers ─────────────────────────────────────────────────────────────────

/// Slice `xml` to the `<Key algorithm="ecdsa">...</Key>` element when `<Key>`
/// elements are present so dual-algorithm keyboxes (ECDSA + RSA) never append
/// RSA certificates onto the ECDSA chain. Falls back to all of `xml` when no
/// `<Key>` wrapper exists.
fn ecdsa_key_section(xml: &str) -> Option<&str> {
   let bytes = xml.as_bytes();
   let mut i = 0;
   let mut saw_key_tag = false;
   while i + 4 < bytes.len() {
      if bytes[i] == b'<'
         && bytes.get(i + 1..i + 4).is_some_and(|s| s.eq_ignore_ascii_case(b"key"))
         && bytes
            .get(i + 4)
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>')
      {
         saw_key_tag = true;
         let gt_rel = bytes[i + 4..].iter().position(|&b| b == b'>')?;
         let open_end = i + 4 + gt_rel;
         if tag_has_ecdsa_algorithm(&xml[i..=open_end]) {
            let body_start = open_end + 1;
            if let Some(close_rel) = find_close_key_tag(&bytes[body_start..]) {
               return Some(&xml[body_start..body_start + close_rel]);
            }
            return Some(&xml[body_start..]);
         }
         i = open_end + 1;
      } else {
         i += 1;
      }
   }
   (!saw_key_tag).then_some(xml)
}

fn tag_has_ecdsa_algorithm(open_tag: &str) -> bool {
   let b = open_tag.as_bytes();
   for i in 1..b.len() {
      if b[i - 1].is_ascii_whitespace()
         && b.get(i..i + 9)
            .is_some_and(|s| s.eq_ignore_ascii_case(b"algorithm"))
      {
         let mut p = i + 9;
         while b.get(p).is_some_and(u8::is_ascii_whitespace) {
            p += 1;
         }
         if b.get(p) != Some(&b'=') {
            continue;
         }
         p += 1;
         while b.get(p).is_some_and(u8::is_ascii_whitespace) {
            p += 1;
         }
         let Some(&quote) = b.get(p).filter(|&&c| c == b'"' || c == b'\'') else {
            continue;
         };
         p += 1;
         if b.get(p..p + 5)
            .is_some_and(|s| s.eq_ignore_ascii_case(b"ecdsa"))
            && b.get(p + 5) == Some(&quote)
         {
            return true;
         }
      }
   }
   false
}

fn find_close_key_tag(bytes: &[u8]) -> Option<usize> {
   let mut i = 0;
   while i + 5 <= bytes.len() {
      if bytes[i] == b'<'
         && bytes.get(i + 1) == Some(&b'/')
         && bytes
            .get(i + 2..i + 5)
            .is_some_and(|s| s.eq_ignore_ascii_case(b"key"))
      {
         let mut p = i + 5;
         while bytes.get(p).is_some_and(u8::is_ascii_whitespace) {
            p += 1;
         }
         if bytes.get(p) == Some(&b'>') {
            return Some(i);
         }
      }
      i += 1;
   }
   None
}

fn parse_ec_private_key(section: &str, bad: &dyn Fn(&str) -> Error) -> Result<SecretKey> {
   if let Some(start) = section.find("-----BEGIN EC PRIVATE KEY-----") {
      let begin = "-----BEGIN EC PRIVATE KEY-----";
      let end = "-----END EC PRIVATE KEY-----";
      let body: String = section
         .get(start + begin.len()..)
         .and_then(|rest| rest.split_once(end).map(|(b, _)| b))
         .ok_or_else(|| bad("unterminated private key"))?
         .chars()
         .filter(|c| !c.is_whitespace())
         .collect();
      let der = BASE64
         .decode(body.as_bytes())
         .map_err(|_| bad("private key is not base64"))?;
      return SecretKey::from_sec1_der(&der).map_err(|_| bad("private key is not SEC1 P-256"));
   }
   if let Some(start) = section.find("-----BEGIN PRIVATE KEY-----") {
      let begin = "-----BEGIN PRIVATE KEY-----";
      let end = "-----END PRIVATE KEY-----";
      let body: String = section
         .get(start + begin.len()..)
         .and_then(|rest| rest.split_once(end).map(|(b, _)| b))
         .ok_or_else(|| bad("unterminated private key"))?
         .chars()
         .filter(|c| !c.is_whitespace())
         .collect();
      let der = BASE64
         .decode(body.as_bytes())
         .map_err(|_| bad("private key is not base64"))?;
      return SecretKey::from_pkcs8_der(&der).map_err(|_| bad("private key is not PKCS#8 P-256"));
   }
   Err(bad("no EC private key"))
}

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
      let Some((block, tail)) = after.split_once(&end) else {
         break;
      };
      let body: String = block.chars().filter(|c| !c.is_whitespace()).collect();
      if let Ok(der) = BASE64.decode(body.as_bytes()) {
         out.push(der);
      }
      rest = tail;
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
/// `challenge` and, when `device` is given, its `KeyDescription` fields
/// patched to match that phone.
fn template_extensions(
   challenge: &str,
   device: Option<&crate::types::SignupDevice>,
) -> Result<Vec<u8>> {
   const OFFICIAL_X_CERT_DIGEST: [u8; 32] = [
      0x0f, 0xd9, 0xa0, 0xcf, 0xb0, 0x7b, 0x65, 0x95, 0x09, 0x97, 0xb4, 0xea, 0xeb, 0xdc, 0x53,
      0x93, 0x13, 0x92, 0x39, 0x1a, 0xa4, 0x06, 0x53, 0x8a, 0x3b, 0x04, 0x07, 0x3b, 0xc2, 0xce,
      0x2f, 0xe9,
   ];
   const TEMPLATE_VCODE_TLV: [u8; 6] = [0x02, 0x04, 0x12, 0xa0, 0xd4, 0x51];
   const TEMPLATE_CERT_DIGEST: [u8; 32] = [
      0x00, 0xc6, 0x7d, 0x98, 0x34, 0x42, 0x93, 0xa6, 0x50, 0x1e, 0xa7, 0x33, 0x71, 0x30, 0x7a,
      0x36, 0xf5, 0x58, 0x68, 0x60, 0xa4, 0x20, 0x67, 0x11, 0xbb, 0x55, 0x55, 0xc6, 0x49, 0x85,
      0xa0, 0x19,
   ];
   const TEMPLATE_BOOT_KEY: [u8; 32] = [
      0x5e, 0x0b, 0xd1, 0xf9, 0x0f, 0x86, 0xe6, 0xd2, 0x02, 0xd4, 0xd4, 0x14, 0xeb, 0xfa, 0x2c,
      0x4b, 0x2c, 0x1e, 0x06, 0x66, 0x31, 0x57, 0xd4, 0xaa, 0x4a, 0xc9, 0x83, 0x47, 0x98, 0x4d,
      0x20, 0x2b,
   ];
   const TEMPLATE_BOOT_HASH: [u8; 32] = [
      0x1f, 0x83, 0xe7, 0x04, 0x30, 0x57, 0xa3, 0xc8, 0x67, 0xec, 0x18, 0x17, 0x1f, 0x9a, 0x89,
      0x8c, 0x65, 0xe3, 0x5b, 0xeb, 0x06, 0xe3, 0x8f, 0x90, 0xc8, 0x7b, 0x12, 0x7e, 0xdd, 0xc0,
      0xf0, 0x7a,
   ];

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
   if let Some(device) = device {
      let patch_be = |buf: &mut [u8], marker: &[u8], val: u64, n: usize| {
         if let Some(at) = buf.windows(marker.len()).position(|w| w == marker) {
            let be = val.to_be_bytes();
            let start = at + marker.len();
            if let Some(dst) = buf.get_mut(start..start + n) {
               dst.copy_from_slice(&be[8 - n..]);
            }
         }
      };
      let now_ms =
         u64::try_from((OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000).max(5_000))
            .unwrap_or(5_000)
            - 5_000;
      patch_be(&mut seq, &[0xBF, 0x85, 0x3D, 0x08, 0x02, 0x06], now_ms, 6);
      if let Ok(vc) = device.app.version_code.trim().parse::<u32>()
         && vc > 0
         && let Some(at) = seq
            .windows(TEMPLATE_VCODE_TLV.len())
            .position(|w| w == TEMPLATE_VCODE_TLV)
      {
         seq[at + 2..at + 6].copy_from_slice(&vc.to_be_bytes());
      }
      if let Some(at) = seq
         .windows(TEMPLATE_CERT_DIGEST.len())
         .position(|w| w == TEMPLATE_CERT_DIGEST)
      {
         seq[at..at + 32].copy_from_slice(&OFFICIAL_X_CERT_DIGEST);
      }
      if let Some(seed) = device
         .rest
         .get("seed")
         .and_then(serde_json::Value::as_str)
         .filter(|s| !s.is_empty())
      {
         let bk = digest::digest(&digest::SHA256, format!("bootkey:{seed}").as_bytes());
         let bh = digest::digest(&digest::SHA256, format!("boothash:{seed}").as_bytes());
         if let Some(at) = seq
            .windows(TEMPLATE_BOOT_KEY.len())
            .position(|w| w == TEMPLATE_BOOT_KEY)
         {
            seq[at..at + 32].copy_from_slice(bk.as_ref());
         }
         if let Some(at) = seq
            .windows(TEMPLATE_BOOT_HASH.len())
            .position(|w| w == TEMPLATE_BOOT_HASH)
         {
            seq[at..at + 32].copy_from_slice(bh.as_ref());
         }
      }
      if let Some(rel) = device
         .rest
         .get("release")
         .and_then(|v| {
            v.as_str()
               .and_then(|s| s.trim().parse::<u64>().ok())
               .or_else(|| v.as_u64())
         })
         .filter(|rel| (13..=20).contains(rel))
      {
         patch_be(
            &mut seq,
            &[0xBF, 0x85, 0x41, 0x05, 0x02, 0x03],
            rel * 10_000,
            3,
         );
      }
      if let Some(sp) = device
         .rest
         .get("securityPatch")
         .and_then(serde_json::Value::as_str)
      {
         let digits: String = sp.bytes().filter(u8::is_ascii_digit).map(char::from).collect();
         if digits.len() == 8
            && let (Ok(ym), Ok(ymd)) = (digits[..6].parse::<u64>(), digits.parse::<u64>())
         {
            patch_be(&mut seq, &[0xBF, 0x85, 0x42, 0x05, 0x02, 0x03], ym, 3);
            patch_be(&mut seq, &[0xBF, 0x85, 0x4E, 0x06, 0x02, 0x04], ymd, 4);
            patch_be(&mut seq, &[0xBF, 0x85, 0x4F, 0x06, 0x02, 0x04], ymd, 4);
         }
      }
   }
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

fn cert_validity_span(cert: &[u8]) -> Option<i64> {
   let tbs = children(children(cert)?.first()?)?;
   let validity = children(tbs.get(4)?)?;
   let not_before = parse_asn1_time(validity.first()?)?;
   let not_after = parse_asn1_time(validity.get(1)?)?;
   Some(not_after.saturating_sub(not_before))
}

fn detect_keybox_kind(certs: &[Vec<u8>]) -> KeyboxKind {
   let has_rkp_ca = certs.iter().any(|der| {
      der.windows(8).any(|w| w == b"Droid CA")
         || der.windows(18).any(|w| w == b"Key Attestation CA")
   });
   if has_rkp_ca {
      return KeyboxKind::Rkp;
   }
   if let Some(leaf) = certs.first()
      && let Some(span) = cert_validity_span(leaf)
      && span <= 120 * 86_400
   {
      return KeyboxKind::Rkp;
   }
   KeyboxKind::Hardware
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
   sample_keybox_xml_kind(0x11, "Example Attestation CA", "Example Attestation Root", b"200101000000Z", b"450101000000Z")
}

#[cfg(test)]
pub(crate) fn sample_rkp_keybox_xml() -> String {
   sample_keybox_xml_kind(0x55, "Droid CA3", "Key Attestation CA1", b"261215000000Z", b"450101000000Z")
}

#[cfg(test)]
pub(crate) fn sample_keybox_xml_kind(
   leaf_serial: u8,
   ca_cn: &str,
   root_cn: &str,
   not_before: &[u8],
   not_after: &[u8],
) -> String {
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

   let validity = {
      let mut spans = tlv(0x17, not_before);
      spans.extend(tlv(0x17, not_after));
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
      cert(leaf_serial, &device, ca_cn, "Android Keystore Key"),
      cert(0x22, &ca, ca_cn, ca_cn),
      cert(0x33, &ca, root_cn, ca_cn),
      cert(0x44, &ca, root_cn, root_cn),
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
      // Every brand yields a stable, parseable device, with URLEncoder.encode on spaced models.
      let px = Device::of(Brand::Google, 1); // Pixel 8 Pro
      assert_eq!(px.presented().model, "Pixel+8+Pro");
      assert_eq!(px.presented().os_version, "Pixel+8+Pro/17.");
      assert!(px.user_agent().contains(" Pixel+8+Pro/17 (Google;Pixel+8+Pro;google;husky;0;;1;2015)"), "{}", px.user_agent());
      for brand in Brand::ALL {
         assert_eq!(Brand::parse(brand.as_str()), Some(brand));
         let one = Device::of(brand, 42);
         assert_eq!(one, Device::of(brand, 42));
         assert!(!one.user_agent().is_empty());
      }
   }

   #[test]
   fn forge_for_patches_imported_signup_device_fields() {
      let keybox = Keybox::parse(&sample_keybox_xml()).unwrap();
      let mut device = crate::types::SignupDevice::default();
      device.app.version_code = "312543001".to_owned();
      device.rest.insert("seed".to_owned(), serde_json::json!("abcseed"));
      device.rest.insert("release".to_owned(), serde_json::json!("17"));
      device
         .rest
         .insert("securityPatch".to_owned(), serde_json::json!("2026-09-01"));

      let forged = keybox
         .forge_for(
            "2135",
            "11111111-2222-4333-8444-555555555555",
            "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
            Some(&device),
         )
         .unwrap();
      let chain = forged
         .variables
         .split("certificate_chain_base64\":\"")
         .nth(1)
         .unwrap()
         .split('"')
         .next()
         .unwrap();
      let leaf = BASE64
         .decode(chain.split(',').next().unwrap().as_bytes())
         .unwrap();
      let expected_bk = digest::digest(&digest::SHA256, b"bootkey:abcseed");
      let expected_bh = digest::digest(&digest::SHA256, b"boothash:abcseed");
      assert!(leaf.windows(32).any(|w| w == expected_bk.as_ref()));
      assert!(leaf.windows(32).any(|w| w == expected_bh.as_ref()));
      assert!(leaf.windows(4).any(|w| w == 312_543_001_u32.to_be_bytes()));
      assert!(leaf.windows(4).any(|w| w == 20_260_901_u32.to_be_bytes()));
   }

   #[test]
   fn multi_algorithm_keybox_ignores_rsa_key_and_certificates() {
      let ecdsa_xml = sample_keybox_xml();
      let ec_start = ecdsa_xml.find("<Key algorithm=\"ecdsa\">").unwrap();
      let ec_end = ecdsa_xml.find("</Key>").unwrap() + "</Key>".len();
      let ec_block = &ecdsa_xml[ec_start..ec_end];
      let rsa_block = ec_block
         .replace("algorithm=\"ecdsa\"", "algorithm=\"rsa\"")
         .replace("BEGIN EC PRIVATE KEY", "BEGIN RSA PRIVATE KEY")
         .replace("END EC PRIVATE KEY", "END RSA PRIVATE KEY");

      // ECDSA followed by RSA (standard hardware factory keybox layout).
      let ecdsa_then_rsa = ecdsa_xml.replace("</Key>", &format!("</Key>\n    {rsa_block}"));
      let kb = Keybox::parse(&ecdsa_then_rsa).unwrap();
      assert_eq!(kb.certs.len(), 4, "must not append RSA certificates");
      assert_eq!(kb.fingerprint(), "11");
      let forged = kb
         .forge("2135", "11111111-2222-4333-8444-555555555555", "dev")
         .unwrap();
      let chain = forged
         .variables
         .split("certificate_chain_base64\":\"")
         .nth(1)
         .unwrap()
         .split('"')
         .next()
         .unwrap();
      assert_eq!(chain.split(',').count(), 5);

      // RSA followed by ECDSA (single quotes / uppercase attribute).
      let rsa_first = ecdsa_xml.replace(
         ec_block,
         &format!(
            "{rsa_block}\n    {}",
            ec_block.replace("algorithm=\"ecdsa\"", "algorithm='ECDSA'")
         ),
      );
      let kb2 = Keybox::parse(&rsa_first).unwrap();
      assert_eq!(kb2.certs.len(), 4);
      assert_eq!(kb2.fingerprint(), "11");

      // RSA-only keybox must fail instead of reading RSA certs.
      let rsa_only = ecdsa_xml.replace(ec_block, &rsa_block);
      assert!(Keybox::parse(&rsa_only).is_err());
   }

   #[test]
   fn pkcs8_ec_private_key_in_ecdsa_keybox_parses() {
      use p256::pkcs8::EncodePrivateKey as _;
      let xml = sample_keybox_xml();
      let kb0 = Keybox::parse(&xml).unwrap();
      let pkcs8_b64 = BASE64.encode(kb0.key.to_pkcs8_der().unwrap().as_bytes());
      let begin = "-----BEGIN EC PRIVATE KEY-----";
      let end = "-----END EC PRIVATE KEY-----";
      let s = xml.find(begin).unwrap();
      let e = xml.find(end).unwrap() + end.len();
      let pkcs8_xml = format!(
         "{}-----BEGIN PRIVATE KEY-----\n{pkcs8_b64}\n-----END PRIVATE KEY-----{}",
         &xml[..s],
         &xml[e..],
      );
      let kb1 = Keybox::parse(&pkcs8_xml).unwrap();
      assert_eq!(kb1.certs.len(), 4);
      assert_eq!(kb1.fingerprint(), "11");
   }

   #[test]
   fn keybox_kind_detects_hardware_vs_rkp() {
      let hw = Keybox::parse(&sample_keybox_xml()).unwrap();
      assert_eq!(hw.kind, KeyboxKind::Hardware);

      let rkp = Keybox::parse(&sample_rkp_keybox_xml()).unwrap();
      assert_eq!(rkp.kind, KeyboxKind::Rkp);

      let short_lived = sample_keybox_xml_kind(
         0x66,
         "OEM Attestation CA",
         "OEM Root",
         b"261201000000Z",
         b"261220000000Z",
      );
      assert_eq!(Keybox::parse(&short_lived).unwrap().kind, KeyboxKind::Rkp);
   }
}
