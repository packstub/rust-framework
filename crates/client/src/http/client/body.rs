use std::path::{Path, PathBuf};

use bytes::Bytes;
use http::header::{self, HeaderMap};
use http::{HeaderValue, Method};
use reqwest::multipart::{self, Form};

use super::attachment::{Attachment, Source};
use super::request::{SentBody, SentFile};
use super::{Error, InvalidRequest, Request};

#[derive(Clone, Default)]
pub(crate) enum Payload {
    #[default]
    Empty,
    Bytes(Bytes),
    Form(Vec<(String, String)>),
    File(PathBuf),
}

#[derive(Clone)]
pub(super) struct FilePart {
    pub(super) name: String,
    pub(super) attachment: Attachment,
}

#[derive(Clone)]
pub(super) enum Outgoing {
    Bytes(Bytes),
    File(PathBuf),
    Multipart {
        fields: Vec<(String, String)>,
        parts: Vec<FilePart>,
    },
}

impl Outgoing {
    pub(super) fn prepare(
        payload: &Payload,
        attachments: &[FilePart],
        headers: &mut HeaderMap,
        base_path: &Path,
    ) -> Result<Self, Error> {
        if attachments.is_empty() {
            return Ok(match payload {
                Payload::Empty => Self::Bytes(Bytes::new()),
                Payload::Bytes(body) => Self::Bytes(body.clone()),
                Payload::Form(fields) => {
                    headers.insert(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/x-www-form-urlencoded"),
                    );
                    Self::Bytes(encode(fields).into())
                }
                Payload::File(path) => Self::File(base_path.join(path)),
            });
        }

        let fields = match payload {
            Payload::Empty => Vec::new(),
            Payload::Form(fields) => fields.clone(),
            Payload::Bytes(_) | Payload::File(_) => {
                return Err(Error::Invalid(InvalidRequest::new(
                    "files can't be attached to a JSON or raw body: give the other fields to `form` instead",
                )));
            }
        };
        // The multipart encoder leaves line breaks in file names, which would let one rewrite its part's headers...
        if let Some(part) = attachments
            .iter()
            .find(|part| part.attachment.file_name.contains(char::is_control))
        {
            return Err(Error::Invalid(InvalidRequest::new(format!(
                "the file name of the `{}` attachment can't hold a line break or other control character",
                part.name
            ))));
        }
        let parts = attachments
            .iter()
            .map(|part| {
                let mut part = part.clone();
                if let Source::Path(path) = &part.attachment.source {
                    part.attachment.source = Source::Path(base_path.join(path));
                }
                part
            })
            .collect();
        // The multipart content type carries its boundary, so it's set as the body is built...
        headers.remove(header::CONTENT_TYPE);

        Ok(Self::Multipart { fields, parts })
    }

    pub(super) async fn apply(
        &self,
        head: &Request,
        builder: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder, Error> {
        Ok(match self {
            Self::Bytes(body) if body.is_empty() => {
                // The transport leaves an empty body's length out, which some servers refuse with a 411...
                let expects_body = matches!(head.method, Method::POST | Method::PUT | Method::PATCH);
                if expects_body && !head.headers.contains_key(header::CONTENT_LENGTH) {
                    builder.header(header::CONTENT_LENGTH, 0)
                } else {
                    builder
                }
            }
            Self::Bytes(body) => builder.body(body.clone()),
            Self::File(path) => {
                #[cfg(not(target_arch = "wasm32"))]
                let builder = {
                    let (file, length) = open(path).await?;
                    builder
                        .header(header::CONTENT_LENGTH, length)
                        .body(reqwest::Body::from(file))
                };
                #[cfg(target_arch = "wasm32")]
                let builder = builder.body(read(path).await?);
                builder
            }
            Self::Multipart { fields, parts } => {
                let mut form = Form::new();
                for (name, value) in fields {
                    form = form.text(name.clone(), value.clone());
                }
                for part in parts {
                    let attachment = &part.attachment;
                    let body = match &attachment.source {
                        Source::Data(bytes) => {
                            #[cfg(not(target_arch = "wasm32"))]
                            let part = multipart::Part::stream_with_length(
                                reqwest::Body::from(bytes.clone()),
                                bytes.len() as u64,
                            );
                            #[cfg(target_arch = "wasm32")]
                            let part = multipart::Part::bytes(bytes.to_vec());
                            part
                        }
                        Source::Path(path) => {
                            #[cfg(not(target_arch = "wasm32"))]
                            let part = {
                                let (file, length) = open(path).await?;
                                multipart::Part::stream_with_length(reqwest::Body::from(file), length)
                            };
                            #[cfg(target_arch = "wasm32")]
                            let part = multipart::Part::bytes(read(path).await?.to_vec());
                            part
                        }
                    };
                    let body = body
                        .file_name(attachment.file_name.clone())
                        .mime_str(&attachment.content_type())
                        .map_err(|error| {
                            Error::Invalid(
                                InvalidRequest::new(format!(
                                    "the content type of `{}` isn't valid",
                                    attachment.file_name
                                ))
                                .with_source(error),
                            )
                        })?;
                    form = form.part(part.name.clone(), body);
                }
                builder.multipart(form)
            }
        })
    }

    pub(super) async fn snapshot(&self, mut request: Request) -> Result<Request, Error> {
        request.body = match self {
            Self::Bytes(body) => SentBody::Bytes(body.clone()),
            Self::File(path) => SentBody::Bytes(read(path).await?),
            Self::Multipart { fields, parts } => {
                request
                    .headers
                    .insert(header::CONTENT_TYPE, HeaderValue::from_static("multipart/form-data"));
                let mut files = Vec::with_capacity(parts.len());
                for part in parts {
                    let attachment = &part.attachment;
                    let contents = match &attachment.source {
                        Source::Data(bytes) => bytes.clone(),
                        Source::Path(path) => read(path).await?,
                    };
                    files.push(SentFile {
                        name: part.name.clone(),
                        file_name: attachment.file_name.clone(),
                        content_type: attachment.content_type(),
                        contents,
                    });
                }
                SentBody::Multipart {
                    fields: fields.clone(),
                    files,
                }
            }
        };

        Ok(request)
    }
}

pub(super) fn encode(fields: &[(String, String)]) -> String {
    let mut encoded = url::form_urlencoded::Serializer::new(String::new());
    for (name, value) in fields {
        encoded.append_pair(name, value);
    }

    encoded.finish()
}

#[cfg(not(target_arch = "wasm32"))]
async fn open(path: &Path) -> Result<(tokio::fs::File, u64), Error> {
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|error| unreadable(path, error))?;
    let length = file.metadata().await.map_err(|error| unreadable(path, error))?.len();

    Ok((file, length))
}

#[cfg(target_arch = "wasm32")]
pub(super) async fn read(path: &Path) -> Result<Bytes, Error> {
    Err(unreadable(
        path,
        std::io::Error::new(std::io::ErrorKind::Unsupported, "a Worker has no filesystem"),
    ))
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) async fn read(path: &Path) -> Result<Bytes, Error> {
    tokio::fs::read(path)
        .await
        .map(Bytes::from)
        .map_err(|error| unreadable(path, error))
}

fn unreadable(path: &Path, error: std::io::Error) -> Error {
    Error::Invalid(InvalidRequest::new(format!("the file `{}` can't be read", path.display())).with_source(error))
}

impl std::fmt::Debug for Payload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => f.write_str("Empty"),
            Self::Bytes(body) => write!(f, "{} bytes", body.len()),
            Self::Form(fields) => write!(f, "a form of {} fields", fields.len()),
            Self::File(path) => write!(f, "the file {}", path.display()),
        }
    }
}
