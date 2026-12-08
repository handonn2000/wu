//! Credential bytes are hashed locally and never included in diagnostics or disk catalogs.
use crate::{HarnessError, ModelContext};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub fn root(variable: &str, fallback: PathBuf) -> PathBuf {
    std::env::var_os(variable)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or(fallback)
}

pub struct ModelContextSpec<'a> {
    pub files: &'a [PathBuf],
    pub env_prefixes: &'a [&'a str],
    pub ignore_schema_only_json: bool,
}

pub fn compute(binary: &Path, spec: ModelContextSpec<'_>) -> Result<ModelContext, HarnessError> {
    compute_with_version(binary, spec, |binary| {
        crate::executable::binary_version(binary).map(|version| version.to_string())
    })
}

pub(crate) fn compute_without_version_probe(
    binary: &Path,
    spec: ModelContextSpec<'_>,
) -> Result<ModelContext, HarnessError> {
    compute_with_version(binary, spec, |_| None)
}

fn compute_with_version(
    binary: &Path,
    spec: ModelContextSpec<'_>,
    version: impl FnOnce(&Path) -> Option<String>,
) -> Result<ModelContext, HarnessError> {
    let binary = binary
        .canonicalize()
        .unwrap_or_else(|_| binary.to_path_buf());
    let version = version(&binary);
    let mut hash = Sha256::new();
    field(&mut hash, binary.as_os_str().as_encoded_bytes());
    field(
        &mut hash,
        version.as_deref().unwrap_or("unknown").as_bytes(),
    );
    // Unknown-version executables must still invalidate on replacement.
    if let Ok(metadata) = binary.metadata() {
        field(
            &mut hash,
            format!("{:?}:{}", metadata.modified().ok(), metadata.len()).as_bytes(),
        );
    }
    if spec.ignore_schema_only_json {
        hash_files_ignoring_schema_only_json(&mut hash, spec.files.iter());
    } else {
        hash_files(&mut hash, spec.files.iter())?;
    }
    let mut env: Vec<_> = std::env::vars_os()
        .filter(|(key, _)| {
            spec.env_prefixes
                .iter()
                .any(|prefix| key.to_string_lossy().starts_with(prefix))
        })
        .collect();
    env.sort();
    for (key, value) in env {
        field(&mut hash, key.as_encoded_bytes());
        field(&mut hash, value.as_encoded_bytes());
    }
    Ok(ModelContext {
        hash: format!("{:x}", hash.finalize()),
        binary_path: binary,
        binary_version: version,
    })
}

/// Some agents write a schema-only config on first boot, so that file must hash like a missing one.
fn is_schema_only_json(bytes: &[u8]) -> bool {
    serde_json_lenient::from_slice::<serde_json::Value>(bytes)
        .ok()
        .and_then(|config| {
            config
                .as_object()
                .map(|config| config.keys().all(|key| key == "$schema"))
        })
        .unwrap_or(false)
}

fn hash_files_ignoring_schema_only_json<'a>(
    hash: &mut Sha256,
    files: impl Iterator<Item = &'a PathBuf>,
) {
    for path in files {
        field(hash, path.as_os_str().as_encoded_bytes());
        match std::fs::read(path) {
            Ok(bytes) if is_schema_only_json(&bytes) => hash.update([0]),
            Ok(bytes) => {
                hash.update([1]);
                field(hash, &bytes);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => hash.update([0]),
            Err(error) => {
                hash.update([2]);
                field(hash, format!("{:?}", error.kind()).as_bytes());
            }
        }
    }
}

fn field(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

fn hash_files<'a>(
    hash: &mut Sha256,
    files: impl Iterator<Item = &'a PathBuf>,
) -> Result<(), HarnessError> {
    for path in files {
        field(hash, path.as_os_str().as_encoded_bytes());
        match std::fs::read(path) {
            Ok(bytes) => {
                hash.update([1]);
                field(hash, &bytes);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => hash.update([0]),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

pub trait ModelContextExt {
    fn key(&self) -> [u8; 32];
    fn log(&self);
}

impl ModelContextExt for ModelContext {
    fn key(&self) -> [u8; 32] {
        Sha256::digest(self.hash.as_bytes()).into()
    }

    fn log(&self) {
        tracing::info!(
            binary_path = %self.binary_path.display(),
            binary_version = self.binary_version.as_deref().unwrap_or("unknown"),
            "Model discovery binary"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn content_changes_and_missing_files_invalidate_without_exposing_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("auth.json");
        let key = || {
            let mut hash = Sha256::new();
            hash_files(&mut hash, std::iter::once(&file)).unwrap();
            format!("{:x}", hash.finalize())
        };
        let missing = key();
        std::fs::write(&file, "account-one").unwrap();
        let first = key();
        std::fs::write(&file, "account-two").unwrap();
        assert_ne!(first, key());
        assert_ne!(missing, first);
        assert!(!first.contains("account"));
        std::fs::remove_file(&file).unwrap();
        assert_eq!(key(), missing);
    }

    #[test]
    fn schema_only_configs_and_unreadable_files_keep_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("opencode.jsonc");
        let ancestor_file = dir.path().join(".opencode");
        std::fs::write(&ancestor_file, "a file where a folder is expected").unwrap();
        let unreadable = ancestor_file.join("opencode.json");
        let files = [config.clone(), unreadable];
        let key = || {
            let mut hash = Sha256::new();
            hash_files_ignoring_schema_only_json(&mut hash, files.iter());
            format!("{:x}", hash.finalize())
        };
        let missing = key();
        std::fs::write(&config, r#"{"$schema":"https://opencode.ai/config.json"}"#).unwrap();
        assert_eq!(key(), missing, "a schema-only config");
        std::fs::write(
            &config,
            r#"{"$schema":"https://opencode.ai/config.json","model":"a/b"}"#,
        )
        .unwrap();
        assert_ne!(key(), missing);
    }
}
