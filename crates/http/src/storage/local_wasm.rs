//! The local disk driver on wasm32 (Cloudflare Workers), where there is no filesystem: the same API
//! as `local.rs`, refusing every operation. Configure an S3 or R2 disk instead.

use super::{ByteStream, EntryStream, Metadata, ReadFile, error};
use crate::config::filesystems::LocalDisk;
use crate::{Error, Result};
use std::path::PathBuf;
use std::sync::Arc;

const REASON: &str = "local disks on Cloudflare Workers (there is no filesystem)";

pub(crate) struct Local {
    pub root: PathBuf,
    pub mount: Option<String>,
    pub public: bool,
    pub fake: Option<Fake>,
}

#[derive(Debug)]
pub(crate) struct Fake {
    pub name: String,
}

impl Fake {
    pub fn new(name: &str) -> Result<Self> {
        Ok(Self { name: name.into() })
    }
}

impl Local {
    pub fn new(root: PathBuf, config: &LocalDisk) -> Self {
        Self {
            root,
            mount: config.mount.clone(),
            public: config.public,
            fake: None,
        }
    }

    pub fn fake(fake: Fake, config: Option<&LocalDisk>) -> Self {
        Self {
            root: PathBuf::new(),
            mount: config.and_then(|config| config.mount.clone()),
            public: config.is_some_and(|config| config.public),
            fake: Some(fake),
        }
    }

    pub async fn read_range(&self, _path: &str, _range: Option<&str>) -> Result<ReadFile> {
        Err(error::unsupported(REASON))
    }

    pub async fn write(&self, _path: &str, _stream: ByteStream) -> Result<()> {
        Err(error::unsupported(REASON))
    }

    pub async fn rename(&self, _path: &str, _destination: &str) -> Result<bool> {
        Err(error::unsupported(REASON))
    }

    pub async fn metadata(&self, _path: &str) -> Result<Metadata> {
        Err(error::unsupported(REASON))
    }

    pub async fn delete(&self, _path: &str) -> Result<()> {
        Err(error::unsupported(REASON))
    }

    pub async fn delete_many(&self, paths: &[String]) -> Vec<(String, Error)> {
        paths
            .iter()
            .map(|path| (path.clone(), error::unsupported(REASON)))
            .collect()
    }

    pub async fn make_directory(&self, _path: &str) -> Result<()> {
        Err(error::unsupported(REASON))
    }

    pub async fn directory_exists(&self, _path: &str) -> Result<bool> {
        Err(error::unsupported(REASON))
    }

    pub async fn delete_directory(&self, _path: &str) -> Result<()> {
        Err(error::unsupported(REASON))
    }

    pub fn list(self: Arc<Self>, _path: String, _recursive: bool, _directories: bool) -> EntryStream {
        Box::pin(futures_util::stream::once(async { Err(error::unsupported(REASON)) }))
    }

    pub async fn same_root(&self, other: &Self) -> Result<bool> {
        Ok(self.root == other.root)
    }

    pub async fn same_file(&self, _path: &str, _other: &Self, _destination: &str) -> Result<bool> {
        Ok(false)
    }
}

pub(crate) fn stream_file(_file: impl Into<tokio::fs::File>) -> ByteStream {
    Box::pin(futures_util::stream::once(async { Err(error::unsupported(REASON)) }))
}
