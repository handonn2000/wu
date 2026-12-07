use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Result;
use async_trait::async_trait;
use parking_lot::RwLock;

use crate::CancellationToken;

#[async_trait]
pub trait SandboxProvider: Send + Sync + 'static {
    fn id(&self) -> &str;

    async fn open(
        &self,
        root: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Arc<dyn ActiveSandbox>>;
}

#[async_trait]
pub trait ActiveSandbox: Send + Sync + 'static {
    async fn read_file(&self, path: &Path, cancellation: &CancellationToken) -> Result<Vec<u8>>;

    async fn write_file(
        &self,
        path: &Path,
        contents: &[u8],
        cancellation: &CancellationToken,
    ) -> Result<()>;

    async fn execute(
        &self,
        command: SandboxCommand,
        cancellation: &CancellationToken,
    ) -> Result<SandboxOutput>;
}

pub struct SandboxCommand {
    pub program: String,
    pub arguments: Vec<String>,
    pub working_directory: PathBuf,
}

pub struct SandboxOutput {
    pub exit_code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub struct SandboxSelection(RwLock<Arc<dyn SandboxProvider>>);

impl SandboxSelection {
    pub fn new(provider: Arc<dyn SandboxProvider>) -> Self {
        Self(RwLock::new(provider))
    }

    pub fn replace(&self, provider: Arc<dyn SandboxProvider>) -> Arc<dyn SandboxProvider> {
        std::mem::replace(&mut *self.0.write(), provider)
    }

    pub async fn open(
        &self,
        root: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Arc<dyn ActiveSandbox>> {
        let provider = self.0.read().clone();
        provider.open(root, cancellation).await
    }
}
