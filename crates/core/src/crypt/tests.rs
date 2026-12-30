//! Reference payloads using the key `[7; 32]`, or its first 16 bytes for AES-128.

use rstest::rstest;

use super::*;

const PLAINTEXT: &str = "Hello from Laravel, with ünïcödé & </script>";

const LARAVEL_AES_256_CBC: &str = "eyJpdiI6Inl5QmRvUE4wQnN0VW9vOUR1TUloRGc9PSIsInZhbHVlIjoiQzZxQktOa1hrVE5TWEl4YUVCdWlPM2d1cW0xbCszeWpTbHJEMjFNVldXK1lxZXhCSXJMaFNIOTYvdVI3bWY5cERlclBna0p0NXpMS2Z5UjN4d25wTGc9PSIsIm1hYyI6ImU2NGI2ODEzMGU5YWU1MjFhZGEwNDdlZmEyOGQwYmEwOWYyMzgyNzllYmY4NjMyYjNiN2Q1ODFiNGNhYmRjYTgiLCJ0YWciOiIifQ==";
const LARAVEL_AES_128_CBC: &str = "eyJpdiI6InErUHA2aGU2NmpuUHJRdUJWUkFWVEE9PSIsInZhbHVlIjoiREwxWmhFdlcyTHpjWWl0V2wrN3RHNXpLcDh5VU9SQXJXeE9qejk0QjZPZDRJV1BnYU95bzZLcFd3Nm9nNTZ0WjBsS0FGTTBma05Jdi9UcHhQRUNmc2c9PSIsIm1hYyI6IjVhNGJiMWZiNzZjMDUzZDA5YTJiZjJhYzkxZjQ5NGQ2NzE4ZjU1M2FjOGMwYTMzNmJlNDI3NDQzMTE4YTdmMDAiLCJ0YWciOiIifQ==";
const LARAVEL_AES_256_GCM: &str = "eyJpdiI6Ii9RY3hCVEtpM0htVFZWVGoiLCJ2YWx1ZSI6ImJUZ0t0a1NtR2ZwbmxJS0RhTExGRUp3SHBtSW5wZXY2Z2tmdmE5OFZCalhUNTNMUURTTFhheVBFL2pnLzE2a1YiLCJtYWMiOiIiLCJ0YWciOiJ2MThIdWVVSXBsaE1oZldyaWFhUFdnPT0ifQ==";
const LARAVEL_AES_128_GCM: &str = "eyJpdiI6ImpiaVJmaVVvMWhoNzQyN3EiLCJ2YWx1ZSI6IkxGTlhGSDdvc2RLQWFjenRSTktCSm9ZRXhGRENTaTNJZXI1K3J5ay9wNVdjVFRubmlUMEVYTHhOTlJ1ckJWY00iLCJtYWMiOiIiLCJ0YWciOiJrS3luYk11UmVRY3V6NGw1VHZXakhBPT0ifQ==";
/// `rotated`, encrypted with the key `[9; 32]`.
const LARAVEL_PREVIOUS_KEY: &str = "eyJpdiI6IjRnd0dxVjl6djRSN1ZOQzEvRGhOK3c9PSIsInZhbHVlIjoiUE1TS1VDRGZvTXMybjFnd2JkSU00QT09IiwibWFjIjoiMjY0YjcxNzc2YjkwMDJkNjYxNmI1MWU5ZDc1MDE1Yjg1ZWNjMzZiNDM2MmI0NWZkMGM0ODNlMTAwNDFmZWVlYiIsInRhZyI6IiJ9";

fn encrypter(cipher: Cipher) -> Encrypter {
    Encrypter::new(&[7; 32][..cipher.key_size()], cipher).unwrap()
}

fn tamper(payload: &str, change: impl FnOnce(&mut Vec<u8>)) -> String {
    let mut json: serde_json::Value = serde_json::from_slice(&BASE64.decode(payload).unwrap()).unwrap();
    let mut value = BASE64.decode(json["value"].as_str().unwrap()).unwrap();
    change(&mut value);
    json["value"] = BASE64.encode(value).into();

    BASE64.encode(json.to_string())
}

#[rstest]
#[case::aes_256_cbc(Cipher::Aes256Cbc, LARAVEL_AES_256_CBC)]
#[case::aes_128_cbc(Cipher::Aes128Cbc, LARAVEL_AES_128_CBC)]
#[case::aes_256_gcm(Cipher::Aes256Gcm, LARAVEL_AES_256_GCM)]
#[case::aes_128_gcm(Cipher::Aes128Gcm, LARAVEL_AES_128_GCM)]
fn decrypts_laravel_payloads(#[case] cipher: Cipher, #[case] payload: &str) {
    assert_eq!(encrypter(cipher).decrypt_string(payload).as_deref(), Ok(PLAINTEXT));
}

#[rstest]
fn round_trips_with_a_new_iv_each_time(
    #[values(Cipher::Aes128Cbc, Cipher::Aes256Cbc, Cipher::Aes128Gcm, Cipher::Aes256Gcm)] cipher: Cipher,
) {
    let encrypter = encrypter(cipher);
    let first = encrypter.encrypt_string(PLAINTEXT).unwrap();
    let second = encrypter.encrypt_string(PLAINTEXT).unwrap();

    assert_ne!(first, second);
    assert_eq!(encrypter.decrypt_string(&first).as_deref(), Ok(PLAINTEXT));
    assert_eq!(encrypter.decrypt_string(&second).as_deref(), Ok(PLAINTEXT));
}

#[rstest]
fn rejects_tampered_payloads(
    #[values(Cipher::Aes128Cbc, Cipher::Aes256Cbc, Cipher::Aes128Gcm, Cipher::Aes256Gcm)] cipher: Cipher,
) {
    let encrypter = encrypter(cipher);
    let tampered = tamper(&encrypter.encrypt_string("secret").unwrap(), |value| {
        value.iter_mut().for_each(|byte| *byte ^= 1);
    });

    assert!(encrypter.decrypt_string(&tampered).is_err());
}

#[rstest]
fn rejects_truncated_payloads(
    #[values(Cipher::Aes128Cbc, Cipher::Aes256Cbc, Cipher::Aes128Gcm, Cipher::Aes256Gcm)] cipher: Cipher,
) {
    let encrypter = encrypter(cipher);
    let payload = encrypter.encrypt_string(&"secret ".repeat(8)).unwrap();
    let truncated = tamper(&payload, |value| value.truncate(value.len() - 16));

    assert!(encrypter.decrypt_string(&truncated).is_err());
    assert_eq!(
        encrypter.decrypt_string(&payload[..payload.len() - 8]),
        Err(DecryptError::InvalidPayload)
    );
}

#[test]
fn rejects_payloads_encrypted_with_another_key() {
    assert_eq!(
        encrypter(Cipher::Aes256Cbc).decrypt_string(LARAVEL_PREVIOUS_KEY),
        Err(DecryptError::InvalidMac)
    );
}

fn rotated_app() -> App {
    App {
        key: Some(format!("base64:{}", BASE64.encode([7; 32]))),
        previous_keys: vec![format!("base64:{}", BASE64.encode([9; 32]))],
        ..App::default()
    }
}

#[test]
fn decrypts_with_the_current_and_previous_keys_after_rotating() {
    let encrypter = Encrypter::from_config(&rotated_app()).unwrap();

    assert_eq!(encrypter.decrypt_string(LARAVEL_PREVIOUS_KEY).as_deref(), Ok("rotated"));
    assert_eq!(encrypter.decrypt_string(LARAVEL_AES_256_CBC).as_deref(), Ok(PLAINTEXT));
}

#[test]
fn generated_keys_are_valid_for_their_cipher() {
    let app = App {
        key: Some(Encrypter::generate_key(Cipher::Aes256Gcm)),
        cipher: Cipher::Aes256Gcm,
        ..App::default()
    };

    let from_config = Encrypter::from_config(&app).unwrap();
    let from_key = Encrypter::new(app.key.as_deref().unwrap(), Cipher::Aes256Gcm).unwrap();

    let payload = from_key.encrypt_string("secret").unwrap();
    assert_eq!(from_config.decrypt_string(&payload).unwrap(), "secret");
}

#[test]
fn a_key_of_the_wrong_size_is_an_error() {
    let app = App {
        key: Some(Encrypter::generate_key(Cipher::Aes256Cbc)),
        cipher: Cipher::Aes128Cbc,
        ..App::default()
    };

    assert_eq!(
        Encrypter::from_config(&app).unwrap_err(),
        KeyError::InvalidLength {
            cipher: Cipher::Aes128Cbc,
            length: 32
        }
    );
}

#[test]
fn unknown_ciphers_are_unsupported() {
    assert_eq!(
        "aes-256-gcn".parse::<Cipher>(),
        Err(KeyError::UnsupportedCipher("aes-256-gcn".to_owned()))
    );
}

#[rstest]
#[case::not_base64("base64:not-base64!")]
#[case::without_its_prefix("2nLsGFGzyoae2ax3EF2Lyq/hH6QghBGLIq5uL+Gp8/w=")]
fn invalid_previous_keys_are_named_without_blaming_the_current_key(#[case] previous: &str) {
    let app = App {
        previous_keys: vec![format!("base64:{}", BASE64.encode([9; 32])), previous.to_owned()],
        ..rotated_app()
    };
    let error = Encrypter::from_config(&app).unwrap_err();

    assert_eq!(
        error,
        KeyError::InvalidPreviousKey {
            cipher: Cipher::Aes256Cbc,
            position: 2
        }
    );
    assert!(!error.to_string().contains("key:generate"), "{error}");
}
