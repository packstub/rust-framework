use std::fmt;

use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use subtle::ConstantTimeEq;

use crate::Result;
use crate::clock::system_timestamp;
use crate::crypt::{Encrypter, EncrypterInternals};
use crate::time::Timestamp;

/// A user's authenticator secret, last accepted time step, and unused recovery codes.
/// Store this value in an encrypted column and omit it from serialized users.
#[derive(Clone, PartialEq, Eq)]
pub struct TwoFactorCredentials(Stored);

// Only the encrypted column may serialize the secret and recovery codes together...
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Stored {
    secret: TwoFactorSecret,
    last_step: Option<i64>,
    recovery_codes: Vec<String>,
    enabled_at: Timestamp,
}

impl fmt::Debug for TwoFactorCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TwoFactorCredentials")
            .field("enabled_at", &self.enabled_at())
            .finish_non_exhaustive()
    }
}

#[doc(hidden)]
#[derive(Debug)]
pub enum Code {
    Authenticator,
    Recovery,
}

impl TwoFactorCredentials {
    /// Creates credentials for a test user. For a real user, start setup with `TwoFactor::enable`.
    ///
    /// ```
    /// let credentials = laravel::auth::TwoFactorCredentials::generate()?;
    /// assert_eq!(credentials.recovery_codes().len(), 8);
    /// assert_eq!(credentials.current_code().len(), 6);
    /// # Ok::<_, laravel::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Fails if the operating system can't supply random bytes.
    pub fn generate() -> Result<Self> {
        Self::new(TwoFactorSecret::generate()?, None)
    }

    fn new(secret: TwoFactorSecret, last_step: Option<i64>) -> Result<Self> {
        Ok(Self(Stored {
            secret,
            last_step,
            recovery_codes: recovery_codes()?,
            enabled_at: system_timestamp(),
        }))
    }

    /// The recovery codes the user hasn't used yet.
    #[must_use]
    pub fn recovery_codes(&self) -> &[String] {
        &self.0.recovery_codes
    }

    /// When the user confirmed setup.
    #[must_use]
    pub fn enabled_at(&self) -> Timestamp {
        self.0.enabled_at
    }

    /// The six digits an authenticator app displays now, for use in tests.
    #[must_use]
    pub fn current_code(&self) -> String {
        self.0.secret.code_at(system_timestamp())
    }
}

#[doc(hidden)]
pub trait CredentialsInternals: Sized {
    fn encrypt(&self, encrypter: &Encrypter) -> Result<String>;
    fn decrypt(payload: &str, encrypter: &Encrypter) -> Result<(Self, bool)>;
    fn identity(&self) -> &[u8];
    fn regenerate(&mut self) -> Result<()>;
    fn consume(&mut self, given: &str) -> Option<Code>;
}

impl CredentialsInternals for TwoFactorCredentials {
    fn encrypt(&self, encrypter: &Encrypter) -> Result<String> {
        Ok(encrypter.encrypt(&self.0)?)
    }

    fn decrypt(payload: &str, encrypter: &Encrypter) -> Result<(Self, bool)> {
        let (json, key) = encrypter.decrypt_string_with_key(payload)?;
        Ok((Self(serde_json::from_str(&json)?), key > 0))
    }

    fn identity(&self) -> &[u8] {
        &self.0.secret.0
    }

    fn regenerate(&mut self) -> Result<()> {
        self.0.recovery_codes = recovery_codes()?;
        Ok(())
    }

    fn consume(&mut self, given: &str) -> Option<Code> {
        if let Some(matched) = self.0.secret.matches(given) {
            if self.0.last_step.is_some_and(|last| matched <= last) {
                return None;
            }
            self.0.last_step = Some(matched);
            return Some(Code::Authenticator);
        }
        if given.len() != 11 {
            return None;
        }
        let given = given.to_ascii_lowercase();
        let index = self
            .recovery_codes()
            .iter()
            .enumerate()
            .fold(None, |found, (i, candidate)| {
                found.or(bool::from(candidate.as_bytes().ct_eq(given.as_bytes())).then_some(i))
            })?;

        self.0.recovery_codes.remove(index);
        Some(Code::Recovery)
    }
}

#[doc(hidden)]
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TwoFactorSecret([u8; 20]);

impl fmt::Debug for TwoFactorSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TwoFactorSecret([redacted])")
    }
}

impl TwoFactorSecret {
    pub fn generate() -> Result<Self> {
        Ok(Self(random()?))
    }

    pub fn setup_key(&self) -> String {
        const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
        let mut encoded = String::with_capacity(32);
        let mut buffer = 0u16;
        let mut bits = 0;
        for byte in self.0 {
            buffer = (buffer << 8) | u16::from(byte);
            bits += 8;
            while bits >= 5 {
                bits -= 5;
                encoded.push(char::from(ALPHABET[usize::from((buffer >> bits) & 31)]));
            }
        }
        encoded
    }

    pub fn code_at(&self, time: Timestamp) -> String {
        code(&self.0, step(time))
    }

    pub fn confirm(self, given: &str) -> Result<Option<TwoFactorCredentials>> {
        self.matches(given)
            .map(|step| TwoFactorCredentials::new(self, Some(step)))
            .transpose()
    }

    fn matches(&self, given: &str) -> Option<i64> {
        if given.len() != 6 {
            return None;
        }
        let now = step(system_timestamp());
        (now - 1..=now + 1)
            .filter(|&step| bool::from(code(&self.0, step).as_bytes().ct_eq(given.as_bytes())))
            .max()
    }
}

fn step(time: Timestamp) -> i64 {
    time.as_second().div_euclid(30)
}

fn code(secret: &[u8; 20], step: i64) -> String {
    let mut mac = Hmac::<Sha1>::new_from_slice(secret).expect("HMAC accepts keys of any length");
    mac.update(&step.to_be_bytes());
    let hash = mac.finalize().into_bytes();

    // RFC 4226's dynamic truncation takes 31 bits at the offset in the last nibble...
    let offset = usize::from(hash[19] & 15);
    let value = u32::from_be_bytes([hash[offset], hash[offset + 1], hash[offset + 2], hash[offset + 3]]) & 0x7fff_ffff;
    format!("{:06}", value % 1_000_000)
}

fn recovery_codes() -> Result<Vec<String>> {
    const ALPHABET: &[u8; 32] = b"abcdefghijkmnpqrstuvwxyz23456789";
    (0..8)
        .map(|_| {
            let mut code: String = random::<10>()?
                .into_iter()
                .map(|byte| char::from(ALPHABET[usize::from(byte & 31)]))
                .collect();
            code.insert(5, '-');
            Ok(code)
        })
        .collect()
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|error| crate::error::fail(format!("couldn't get random bytes: {error}")))?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    #[test]
    fn codes_match_the_last_six_digits_of_rfc_6238s_sha1_vectors() {
        #[derive(serde::Deserialize)]
        struct Fixture<'a> {
            secret: &'a str,
            vectors: [(i64, &'a str); 6],
        }

        let fixture: Fixture<'_> = serde_json::from_str(include_str!("fixtures/rfc6238-sha1.json")).unwrap();
        let secret = fixture.secret.as_bytes().try_into().unwrap();

        for (seconds, expected) in fixture.vectors {
            assert_eq!(super::code(secret, seconds / 30), &expected[2..]);
        }
    }
}
