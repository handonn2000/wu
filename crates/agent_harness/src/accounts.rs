//! Never refresh tokens, and never write a CLI's credential store outside `activate`.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as BASE64, URL_SAFE_NO_PAD as BASE64_URL};
use http_client::HttpClient;
use i18n::t;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::usage::{PlanUsage, UsageRequest, execute_usage_request};
use crate::{AccountQuotaProvider, AccountSummary, AgentProfileId};

static OPERATIONS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub type Account = AccountSummary;

/// One agent's live login, which Wu backs up into slots and swaps between.
#[async_trait]
pub trait CredentialSlotBackend: Send + Sync + 'static {
    fn profile_id(&self) -> &AgentProfileId;
    fn slug(&self) -> &str;
    fn live_account_key(&self) -> Option<String>;
    async fn detect_live(&self) -> Option<Detected>;
    async fn guard_unidentified_live_login(&self) -> Result<(), String>;
    async fn activate_slot(&self, slot: &Slot) -> Result<(), String>;
    fn slot_usage_request(&self, slot: &Slot) -> Result<UsageRequest, String>;
    async fn live_usage_request(&self) -> Result<UsageRequest, String>;
}

/// Account switching for an agent whose backend is located afresh for every operation, so that
/// changes to its environment variables apply without restarting Wu.
pub struct ManagedAccountQuotaProvider<B: CredentialSlotBackend> {
    profile_id: AgentProfileId,
    locate: fn() -> Result<B, String>,
}

impl<B: CredentialSlotBackend> ManagedAccountQuotaProvider<B> {
    pub const fn new(profile_id: AgentProfileId, locate: fn() -> Result<B, String>) -> Self {
        Self { profile_id, locate }
    }
}

#[async_trait]
impl<B: CredentialSlotBackend> AccountQuotaProvider for ManagedAccountQuotaProvider<B> {
    fn profile_id(&self) -> &AgentProfileId {
        &self.profile_id
    }

    async fn list_accounts(&self, data_dir: &Path) -> Result<Vec<AccountSummary>, String> {
        Stores::new(data_dir).list(&(self.locate)()?).await
    }

    async fn activate_account(&self, account_id: &str, data_dir: &Path) -> Result<(), String> {
        Stores::new(data_dir)
            .activate(&(self.locate)()?, account_id)
            .await
    }

    async fn remove_account(&self, account_id: &str, data_dir: &Path) -> Result<(), String> {
        Stores::new(data_dir)
            .remove(&(self.locate)()?, account_id)
            .await
    }

    async fn fetch_plan_usage(
        &self,
        account_id: Option<&str>,
        data_dir: &Path,
        http: Arc<dyn HttpClient>,
    ) -> Result<PlanUsage, String> {
        let backend = (self.locate)()?;
        let request = match account_id {
            Some(account_id) => {
                Stores::new(data_dir)
                    .usage_request(&backend, account_id)
                    .await?
            }
            None => backend.live_usage_request().await?,
        };
        execute_usage_request(request, http).await
    }
}

pub struct UnmanagedAccountQuotaProvider {
    profile_id: AgentProfileId,
    no_accounts_key: &'static str,
    no_usage_key: &'static str,
}

impl UnmanagedAccountQuotaProvider {
    pub const fn new(
        profile_id: AgentProfileId,
        no_accounts_key: &'static str,
        no_usage_key: &'static str,
    ) -> Self {
        Self {
            profile_id,
            no_accounts_key,
            no_usage_key,
        }
    }
}

#[async_trait]
impl AccountQuotaProvider for UnmanagedAccountQuotaProvider {
    fn profile_id(&self) -> &AgentProfileId {
        &self.profile_id
    }

    fn supports_plan_usage(&self) -> bool {
        false
    }

    async fn list_accounts(&self, _data_dir: &Path) -> Result<Vec<AccountSummary>, String> {
        Ok(Vec::new())
    }

    async fn activate_account(&self, _account_id: &str, _data_dir: &Path) -> Result<(), String> {
        Err(i18n::translate(self.no_accounts_key).to_string())
    }

    async fn remove_account(&self, _account_id: &str, _data_dir: &Path) -> Result<(), String> {
        Err(i18n::translate(self.no_accounts_key).to_string())
    }

    async fn fetch_plan_usage(
        &self,
        _account_id: Option<&str>,
        _data_dir: &Path,
        _http: Arc<dyn HttpClient>,
    ) -> Result<PlanUsage, String> {
        Err(i18n::translate(self.no_usage_key).to_string())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    pub email: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Slot {
    pub id: String,
    pub harness: AgentProfileId,
    pub account_key: String,
    pub profile: Profile,
    pub credentials: Value,
    /// Identity the agent keeps outside its credentials, restored on activate. Saved slots
    /// call it `claudeConfig` because Claude Code was the first agent to need it.
    #[serde(
        default,
        rename = "claudeConfig",
        skip_serializing_if = "Option::is_none"
    )]
    pub identity: Option<Value>,
    pub saved_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
}

pub struct Detected {
    pub account_key: String,
    pub profile: Profile,
    pub credentials: Result<Option<Value>, String>,
    pub identity: Option<Value>,
}

/// The slots Wu saves each agent's logins into.
pub struct Stores {
    data_dir: PathBuf,
}

impl Stores {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.to_path_buf(),
        }
    }

    pub fn slots_dir_for_slug(&self, slug: &str) -> PathBuf {
        self.data_dir.join("agent-accounts").join(slug)
    }

    pub async fn list(&self, backend: &impl CredentialSlotBackend) -> Result<Vec<Account>, String> {
        let _operation = OPERATIONS.lock().await;
        let live = self.refresh_live(backend).await?;
        let slug = backend.slug();
        let profile_id = backend.profile_id().clone();
        let slots = self.read_slots(slug)?;
        let live_key = live.as_ref().map(|live| live.account_key.as_str());
        let mut accounts: Vec<Account> = slots
            .iter()
            .map(|slot| Account {
                id: slot.id.clone(),
                harness: profile_id.clone(),
                label: slot.profile.email.clone(),
                plan: slot.profile.plan.clone(),
                active: live_key == Some(slot.account_key.as_str()),
            })
            .collect();
        if let Some(live) = &live
            && !slots
                .iter()
                .any(|slot| slot.account_key == live.account_key)
        {
            accounts.push(Account {
                id: slot_id_for(slug, &live.account_key),
                harness: profile_id,
                label: live.profile.email.clone(),
                plan: live.profile.plan.clone(),
                active: true,
            });
        }
        Ok(accounts)
    }

    pub async fn activate(
        &self,
        backend: &impl CredentialSlotBackend,
        account_id: &str,
    ) -> Result<(), String> {
        let slot_file = self.slot_file(backend.slug(), account_id)?;
        let _operation = OPERATIONS.lock().await;
        let live = self.refresh_live(backend).await?;
        match &live {
            Some(Detected {
                credentials: Err(reason),
                ..
            }) => {
                return Err(t!(
                    "Couldn't back up the current login before switching: {reason}",
                    reason = reason
                )
                .to_string());
            }
            None => {
                backend.guard_unidentified_live_login().await?;
            }
            _ => {}
        }
        let slot = read_slot(&slot_file).ok_or_else(|| {
            t!("That saved login no longer exists. Refresh and try again.").to_string()
        })?;
        backend.activate_slot(&slot).await
    }

    pub async fn usage_request(
        &self,
        backend: &impl CredentialSlotBackend,
        account_id: &str,
    ) -> Result<UsageRequest, String> {
        let slug = backend.slug();
        let slot_file = self.slot_file(slug, account_id)?;
        let _operation = OPERATIONS.lock().await;
        let live_key = backend.live_account_key();
        if live_key.is_some_and(|key| slot_id_for(slug, &key) == account_id)
            && let Some(Detected {
                credentials: Err(reason),
                ..
            }) = self.refresh_live(backend).await?
        {
            return Err(reason);
        }
        let slot = read_slot(&slot_file)
            .ok_or_else(|| t!("That saved login no longer exists").to_string())?;
        backend.slot_usage_request(&slot)
    }

    pub async fn remove(
        &self,
        backend: &impl CredentialSlotBackend,
        account_id: &str,
    ) -> Result<(), String> {
        let slug = backend.slug();
        let slot_file = self.slot_file(slug, account_id)?;
        let _operation = OPERATIONS.lock().await;
        let live = self.refresh_live(backend).await?;
        if live.is_some_and(|live| slot_id_for(slug, &live.account_key) == account_id) {
            return Err(t!(
                "That account is signed in right now. Switch to another account before removing it."
            )
            .to_string());
        }
        remove_if_exists(&slot_file)
    }

    pub async fn refresh_live(
        &self,
        backend: &impl CredentialSlotBackend,
    ) -> Result<Option<Detected>, String> {
        let live = backend.detect_live().await;
        let slug = backend.slug();
        if let Some(live) = &live
            && let Ok(Some(credentials)) = &live.credentials
        {
            self.write_slot(
                slug,
                &Slot {
                    id: slot_id_for(slug, &live.account_key),
                    harness: backend.profile_id().clone(),
                    account_key: live.account_key.clone(),
                    profile: live.profile.clone(),
                    credentials: credentials.clone(),
                    identity: live.identity.clone(),
                    saved_at: now_ms(),
                    created_at: None,
                },
            )?;
        }
        Ok(live)
    }

    pub fn slot_file(&self, slug: &str, account_id: &str) -> Result<PathBuf, String> {
        let is_slot_id = account_id.len() == 16
            && account_id
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
        if !is_slot_id {
            return Err(t!("Unknown account").to_string());
        }
        Ok(self
            .slots_dir_for_slug(slug)
            .join(format!("{account_id}.json")))
    }

    pub fn read_slots(&self, slug: &str) -> Result<Vec<Slot>, String> {
        let dir = self.slots_dir_for_slug(slug);
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(t!(
                    "Couldn't read {path}: {error}",
                    path = dir.display(),
                    error = error
                )
                .to_string());
            }
        };
        let mut slots: Vec<Slot> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            })
            .filter_map(|path| {
                let slot = read_slot(&path);
                if slot.is_none() {
                    log::warn!("skipping unreadable saved login {}", path.display());
                }
                slot
            })
            .collect();
        slots.sort_by(|a, b| {
            (a.created_at.unwrap_or(a.saved_at), &a.id)
                .cmp(&(b.created_at.unwrap_or(b.saved_at), &b.id))
        });
        Ok(slots)
    }

    pub fn write_slot(&self, slug: &str, slot: &Slot) -> Result<(), String> {
        let dir = self.slots_dir_for_slug(slug);
        if let Some(root) = dir.parent() {
            private_dir(root)?;
        }
        private_dir(&dir)?;
        let file = dir.join(format!("{}.json", slot.id));
        let created_at = match read_slot(&file) {
            Some(existing) => existing.created_at.unwrap_or(existing.saved_at),
            None => slot.created_at.unwrap_or_else(|| {
                self.read_slots(slug)
                    .unwrap_or_default()
                    .iter()
                    .map(|sibling| sibling.created_at.unwrap_or(sibling.saved_at) + 1)
                    .max()
                    .unwrap_or(slot.saved_at)
                    .max(slot.saved_at)
            }),
        };
        let full = Slot {
            created_at: Some(created_at),
            ..slot.clone()
        };
        let json = serde_json::to_string_pretty(&full).map_err(|error| {
            t!("Couldn't serialize the saved login: {error}", error = error).to_string()
        })?;
        write_file_atomic(&file, json.as_bytes(), true)
    }
}

pub fn slot_id_for(slug: &str, account_key: &str) -> String {
    let digest = Sha256::digest(format!("{slug}:{account_key}").as_bytes());
    hex(&digest[..8])
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub fn read_slot(file: &Path) -> Option<Slot> {
    serde_json::from_slice(&std::fs::read(file).ok()?).ok()
}

pub fn read_json(file: &Path) -> Option<Value> {
    serde_json::from_slice::<Value>(&std::fs::read(file).ok()?)
        .ok()
        .filter(Value::is_object)
}

pub fn str_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

pub fn jwt_claims(jwt: &str) -> Option<Value> {
    let payload = jwt.split('.').nth(1)?;
    let bytes = BASE64_URL
        .decode(payload)
        .or_else(|_| BASE64.decode(payload))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn create_dir_all(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|error| {
        t!(
            "Couldn't create {path}: {error}",
            path = dir.display(),
            error = error
        )
        .to_string()
    })
}

pub fn private_dir(dir: &Path) -> Result<(), String> {
    create_private_dir(dir).map_err(|error| {
        t!(
            "Couldn't create {path}: {error}",
            path = dir.display(),
            error = error
        )
        .to_string()
    })
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && dir.is_dir() => {}
        Err(error) => return Err(error),
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

pub fn remove_if_exists(file: &Path) -> Result<(), String> {
    match std::fs::remove_file(file) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(t!(
            "Couldn't remove {path}: {error}",
            path = file.display(),
            error = error
        )
        .to_string()),
        _ => Ok(()),
    }
}

pub fn write_file_atomic(file: &Path, bytes: &[u8], secret: bool) -> Result<(), String> {
    let dir = file
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = file
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = dir.join(format!(".{name}.{}.tmp", uuid::Uuid::new_v4().simple()));
    let result = write_new_file(&temp, bytes, file_mode(file, secret))
        .and_then(|()| std::fs::rename(&temp, file));
    if result.is_err()
        && let Err(error) = std::fs::remove_file(&temp)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        log::warn!("couldn't remove {}: {error}", temp.display());
    }
    result.map_err(|error| {
        t!(
            "Couldn't write {path}: {error}",
            path = file.display(),
            error = error
        )
        .to_string()
    })
}

#[cfg_attr(not(unix), allow(unused_variables))]
fn file_mode(file: &Path, secret: bool) -> u32 {
    if secret {
        return 0o600;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(metadata) = std::fs::metadata(file) {
            return metadata.permissions().mode() & 0o777;
        }
    }
    0o644
}

#[cfg_attr(not(unix), allow(unused_variables))]
fn write_new_file(path: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, mode);
    let mut handle = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // The umask may have narrowed the mode given at creation.
        handle.set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    handle.write_all(bytes)?;
    handle.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    #[test]
    fn secret_writes_are_exclusive_owner_only_and_never_follow_symlinks() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let target = dir.join("auth.json");
        std::fs::write(&target, "old").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_file_atomic(&target, b"secret", true).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "secret");
        assert_eq!(mode(&target), 0o600);

        let victim = dir.join("victim");
        std::fs::write(&victim, "keep").unwrap();
        let link = dir.join("link.json");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        write_file_atomic(&link, b"secret", true).unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
        assert!(
            !std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(mode(&link), 0o600);

        let names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().all(|name| !name.ends_with(".tmp")),
            "{names:?}"
        );

        let config = dir.join("config.json");
        std::fs::write(&config, "{}").unwrap();
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o640)).unwrap();
        write_file_atomic(&config, b"{\"a\":1}", false).unwrap();
        assert_eq!(mode(&config), 0o640);
    }
}
