//! Shared media storage and base64 helpers for generated images and audio.

use std::future::{Future, IntoFuture};
use std::pin::Pin;

use base64::Engine as _;

use crate::error::ErrorInternals as _;
use crate::{Error, Result};

/// A generated image or audio file waiting to be written to a storage disk.
///
/// Returned by [`GeneratedImage::store`](super::GeneratedImage::store),
/// [`ImageResponse::store`](super::ImageResponse::store), and
/// [`AudioResponse::store`](super::AudioResponse::store). Chain `.disk("public")` before awaiting
/// to target a specific disk.
#[derive(Debug)]
#[must_use = "media is not stored until awaited"]
pub struct PendingMediaStore<'a> {
    bytes: &'a [u8],
    mime_type: &'a str,
    directory: String,
    name: Option<String>,
    disk: Option<String>,
    caller: &'static std::panic::Location<'static>,
}

impl<'a> PendingMediaStore<'a> {
    pub(crate) fn new(
        bytes: &'a [u8],
        mime_type: &'a str,
        directory: impl Into<String>,
        name: Option<String>,
        caller: &'static std::panic::Location<'static>,
    ) -> Self {
        Self {
            bytes,
            mime_type,
            directory: directory.into(),
            name,
            disk: None,
            caller,
        }
    }

    /// Store the file on a named storage disk, such as `"public"` or `"s3"`, instead of the
    /// default disk.
    pub fn disk(mut self, name: impl Into<String>) -> Self {
        self.disk = Some(name.into());
        self
    }
}

impl<'a> IntoFuture for PendingMediaStore<'a> {
    type Output = Result<String>;
    type IntoFuture = Pin<Box<dyn Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        let caller = self.caller;
        let bytes = self.bytes.to_vec();
        let filename = self.name.unwrap_or_else(|| {
            let mime = mime_essence(self.mime_type);
            format!("{}.{}", crate::str::random(40), extension_for_mime(&mime))
        });
        let directory = self.directory.trim_matches('/');
        let path = if directory.is_empty() {
            filename
        } else {
            format!("{directory}/{}", filename.trim_start_matches('/'))
        };
        let disk_name = self.disk;

        Box::pin(async move {
            let result = match disk_name {
                Some(name) => {
                    let disk = crate::storage::disk(&name)?;
                    disk.put(&path, bytes).await
                }
                None => crate::storage::put(&path, bytes).await,
            };
            result.map(|()| path).map_err(|error| error.returned_at(caller))
        })
    }
}

pub(crate) fn mime_essence(mime_type: &str) -> String {
    mime_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

pub(crate) fn extension_for_mime(essence: &str) -> &'static str {
    match essence {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "audio/wav" | "audio/x-wav" => "wav",
        "audio/opus" => "opus",
        "audio/pcm" | "audio/l16" => "pcm",
        "audio/ogg" => "ogg",
        "audio/flac" => "flac",
        "audio/aac" => "aac",
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => "m4a",
        "audio/webm" | "video/webm" => "webm",
        "video/mp4" => "mp4",
        "audio/ulaw" => "ulaw",
        "audio/alaw" => "alaw",
        "audio/mpeg" | "audio/mp3" => "mp3",
        _ => "bin",
    }
}

/// Encode bytes as a standard `data:<mime>;base64,<payload>` URL.
pub(crate) fn data_url(bytes: &[u8], mime_type: &str) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    format!("data:{mime_type};base64,{encoded}")
}

/// Decode a base64 payload returned by an AI provider into raw bytes.
pub(crate) fn decode_base64(provider: &str, encoded: &str, label: &str) -> Result<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .map_err(|error| {
            Error::msg(format!(
                "AI provider `{provider}` returned invalid base64 {label}: {error}"
            ))
        })
}

/// Serde adapter that serializes `Vec<u8>` as a standard base64 string.
pub(crate) mod base64_bytes {
    use base64::Engine as _;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(crate) fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&base64::engine::general_purpose::STANDARD.encode(bytes))
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(serde::de::Error::custom)
    }
}
