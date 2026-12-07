//! Never refresh tokens, and never write Claude Code's credential store outside `activate`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_harness::accounts::{
    CredentialSlotBackend, Detected, ManagedAccountQuotaProvider, Profile, Slot, create_dir_all,
    read_json, str_field, write_file_atomic,
};
use agent_harness::usage::{PlanUsage, UsageRequest, UsageWindow, env_dir, parse_when};
use agent_harness::{AccountQuotaProvider, AgentProfileId};
use async_trait::async_trait;
use i18n::t;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::CLAUDE_CODE_PROFILE_ID;

static BACKEND_PROFILE_ID: AgentProfileId = CLAUDE_CODE_PROFILE_ID;

pub const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";

/// Machine-shared MCP and plugin tokens stored beside `claudeAiOauth`; the live copies win on activate.
const CLAUDE_SHARED_CREDENTIAL_KEYS: &[&str] = &[
    "mcpOAuth",
    "mcpOAuthClientConfig",
    "mcpXaaIdp",
    "mcpXaaIdpConfig",
    "pluginSecrets",
];

pub fn claude_quota_provider() -> Arc<dyn AccountQuotaProvider> {
    Arc::new(ManagedAccountQuotaProvider::new(
        CLAUDE_CODE_PROFILE_ID,
        ClaudeSlotBackend::locate,
    ))
}

pub struct ClaudeSlotBackend {
    config_dir: PathBuf,
    config_file: PathBuf,
    keychain: Option<Box<dyn Keychain>>,
}

impl ClaudeSlotBackend {
    fn locate() -> Result<Self, String> {
        let home = agent_harness::executable::home_dir()
            .ok_or_else(|| t!("Couldn't find your home directory").to_string())?;
        let claude_dir = env_dir("CLAUDE_CONFIG_DIR");
        Ok(Self {
            config_file: match &claude_dir {
                Some(dir) => dir.join(".claude.json"),
                None => home.join(".claude.json"),
            },
            keychain: system_keychain(claude_dir.as_deref()),
            config_dir: claude_dir.unwrap_or_else(|| home.join(".claude")),
        })
    }

    fn credentials_file(&self) -> PathBuf {
        self.config_dir.join(".credentials.json")
    }

    fn claude_identity(&self) -> Option<(String, Profile, Value)> {
        let config = read_json(&self.config_file)?;
        let oauth = config.get("oauthAccount")?.clone();
        let email = str_field(&oauth, "emailAddress")?;
        let account_key = str_field(&oauth, "accountUuid").unwrap_or_else(|| email.clone());
        let profile = Profile {
            email,
            display_name: str_field(&oauth, "displayName"),
            organization: str_field(&oauth, "organizationName"),
            plan: claude_plan(
                str_field(&oauth, "organizationType").as_deref(),
                str_field(&oauth, "organizationRateLimitTier").as_deref(),
            ),
        };
        let mut claude_config = json!({ "oauthAccount": oauth });
        if let Some(user_id) = config.get("userID").filter(|value| value.is_string())
            && let Some(map) = claude_config.as_object_mut()
        {
            map.insert("userID".into(), user_id.clone());
        }
        Some((account_key, profile, claude_config))
    }

    async fn detect_claude(&self) -> Option<Detected> {
        let (account_key, profile, claude_config) = self.claude_identity()?;
        Some(Detected {
            account_key,
            profile,
            credentials: self.read_claude_credentials().await,
            identity: Some(claude_config),
        })
    }

    /// Keychain first, matching Claude Code: the file is a fallback it often leaves stale beside a Keychain login.
    async fn read_claude_credentials(&self) -> Result<Option<Value>, String> {
        if let Some(keychain) = &self.keychain
            && let Some(credentials) = keychain.read().await?
        {
            return Ok(Some(credentials));
        }
        Ok(read_json(&self.credentials_file()))
    }

    async fn claude_login_present(&self) -> bool {
        if let Some(keychain) = &self.keychain
            && keychain.has_item().await
        {
            return true;
        }
        self.credentials_file().exists()
    }

    async fn write_claude_credentials(&self, credentials: &Value) -> Result<(), String> {
        let json = credentials.to_string();
        let file = self.credentials_file();
        if let Some(keychain) = &self.keychain
            && (keychain.has_item().await || !file.exists())
        {
            return keychain.write(&json).await;
        }
        create_dir_all(&self.config_dir)?;
        write_file_atomic(&file, json.as_bytes(), true)
    }

    async fn activate_claude(&self, slot: &Slot) -> Result<(), String> {
        let config_file = &self.config_file;
        let config = read_json(config_file);
        if config.is_none() && config_file.exists() {
            return Err(
                t!("~/.claude.json exists but couldn't be parsed, so it was left alone. Fix or remove the file and try again.")
                    .to_string(),
            );
        }
        let mut merged = config.unwrap_or_else(|| json!({}));
        let map = merged
            .as_object_mut()
            .ok_or_else(|| t!("~/.claude.json is not a JSON object. Not switching.").to_string())?;
        let (oauth_account, user_id) = match &slot.identity {
            Some(config) => (
                config.get("oauthAccount").cloned(),
                config.get("userID").cloned(),
            ),
            None => (None, None),
        };
        map.insert(
            "oauthAccount".into(),
            oauth_account.unwrap_or_else(|| {
                json!({
                    "accountUuid": slot.account_key,
                    "emailAddress": slot.profile.email,
                    "organizationName": slot.profile.organization,
                    "displayName": slot.profile.display_name,
                })
            }),
        );
        match user_id.filter(Value::is_string) {
            Some(user_id) => {
                map.insert("userID".into(), user_id);
            }
            None => {
                map.remove("userID");
            }
        }

        let live = self.read_claude_credentials().await?;
        let credentials = compose_claude_credentials(&slot.credentials, live.as_ref());
        self.write_claude_credentials(&credentials).await?;
        if let Err(error) = write_file_atomic(config_file, merged.to_string().as_bytes(), false) {
            // Credentials without the matching identity would be snapshotted into the wrong slot.
            if let Some(live) = &live
                && let Err(restore_error) = self.write_claude_credentials(live).await
            {
                log::error!("restoring Claude credentials after a failed switch: {restore_error}");
            }
            return Err(error);
        }
        Ok(())
    }
}

#[async_trait]
impl CredentialSlotBackend for ClaudeSlotBackend {
    fn profile_id(&self) -> &AgentProfileId {
        &BACKEND_PROFILE_ID
    }

    fn slug(&self) -> &str {
        "claude-code"
    }

    fn live_account_key(&self) -> Option<String> {
        self.claude_identity().map(|identity| identity.0)
    }

    async fn detect_live(&self) -> Option<Detected> {
        self.detect_claude().await
    }

    async fn guard_unidentified_live_login(&self) -> Result<(), String> {
        if self.claude_login_present().await {
            return Err(
                t!("Claude Code is signed in, but ~/.claude.json doesn't say which account it is, so the login can't be backed up. Not switching.")
                    .to_string(),
            );
        }
        Ok(())
    }

    async fn activate_slot(&self, slot: &Slot) -> Result<(), String> {
        self.activate_claude(slot).await
    }

    fn slot_usage_request(&self, slot: &Slot) -> Result<UsageRequest, String> {
        claude_usage_request(&slot.credentials)
    }

    async fn live_usage_request(&self) -> Result<UsageRequest, String> {
        claude_live_usage_request().await
    }
}

#[async_trait]
trait Keychain: Send + Sync {
    async fn has_item(&self) -> bool;
    async fn read(&self) -> Result<Option<Value>, String>;
    async fn write(&self, json: &str) -> Result<(), String>;
}

#[cfg(target_os = "macos")]
struct SystemKeychain {
    service: String,
}

#[cfg(target_os = "macos")]
#[async_trait]
impl Keychain for SystemKeychain {
    async fn has_item(&self) -> bool {
        keychain::item_exists(&self.service).await
    }

    async fn read(&self) -> Result<Option<Value>, String> {
        keychain::read_credentials(&self.service).await
    }

    async fn write(&self, json: &str) -> Result<(), String> {
        const UNANSWERED_PROMPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
        let service = self.service.clone();
        let json = json.to_owned();
        // In-process so the secret never appears in another process's arguments.
        let write = tokio::task::spawn_blocking(move || {
            security_framework::passwords::set_generic_password(
                &service,
                &keychain::account(),
                json.as_bytes(),
            )
        });
        match tokio::time::timeout(UNANSWERED_PROMPT_TIMEOUT, write).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(error))) => {
                Err(t!("Keychain write failed: {error}", error = error).to_string())
            }
            Ok(Err(error)) => Err(t!("Keychain write failed: {error}", error = error).to_string()),
            Err(_) => Err(t!("The macOS Keychain didn't answer in time").to_string()),
        }
    }
}

#[cfg(target_os = "macos")]
fn system_keychain(claude_config_dir: Option<&Path>) -> Option<Box<dyn Keychain>> {
    Some(Box::new(SystemKeychain {
        service: claude_keychain_service(claude_config_dir),
    }))
}

#[cfg(not(target_os = "macos"))]
fn system_keychain(_claude_config_dir: Option<&Path>) -> Option<Box<dyn Keychain>> {
    None
}

fn compose_claude_credentials(target: &Value, live: Option<&Value>) -> Value {
    let Some(live) = live.and_then(Value::as_object) else {
        return target.clone();
    };
    let Some(target_map) = target.as_object() else {
        return target.clone();
    };
    if !target_map.contains_key("claudeAiOauth") {
        return target.clone();
    }
    let mut composed: serde_json::Map<String, Value> = target_map
        .iter()
        .filter(|(key, _)| !CLAUDE_SHARED_CREDENTIAL_KEYS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    for key in CLAUDE_SHARED_CREDENTIAL_KEYS {
        if let Some(value) = live.get(*key) {
            composed.insert((*key).to_string(), value.clone());
        }
    }
    Value::Object(composed)
}

pub async fn claude_live_usage_request() -> Result<UsageRequest, String> {
    let credentials = read_claude_credentials()
        .await?
        .ok_or_else(|| t!("Sign in to Claude Code to see usage").to_string())?;
    claude_usage_request(&credentials)
}

fn claude_usage_request(credentials: &Value) -> Result<UsageRequest, String> {
    let oauth = credentials
        .get("claudeAiOauth")
        .ok_or_else(|| t!("Usage is only reported for Claude subscriptions").to_string())?;
    let access_token = str_field(oauth, "accessToken")
        .ok_or_else(|| t!("Sign in to Claude Code to see usage").to_string())?;
    let plan_label = claude_plan(
        str_field(oauth, "subscriptionType")
            .map(|kind| format!("claude_{kind}"))
            .as_deref(),
        str_field(oauth, "rateLimitTier").as_deref(),
    );
    Ok(UsageRequest::new(
        CLAUDE_USAGE_URL,
        vec![
            ("Authorization", format!("Bearer {access_token}")),
            ("anthropic-beta", "oauth-2025-04-20".into()),
            ("Content-Type", "application/json".into()),
        ],
        plan_label,
        claude_usage_windows,
    ))
}

/// Must match the service name Claude Code itself writes.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn claude_keychain_service(config_dir: Option<&Path>) -> String {
    match config_dir {
        None => "Claude Code-credentials".to_string(),
        Some(dir) => {
            let digest = Sha256::digest(dir.to_string_lossy().as_bytes());
            let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
            format!("Claude Code-credentials-{}", &hex[..8])
        }
    }
}

/// Keychain first, matching Claude Code's own precedence.
async fn read_claude_credentials() -> Result<Option<Value>, String> {
    let config_dir = env_dir("CLAUDE_CONFIG_DIR");
    let file = config_dir
        .clone()
        .unwrap_or_else(|| agent_harness::executable::home_or_current_dir().join(".claude"))
        .join(".credentials.json");
    #[cfg(target_os = "macos")]
    {
        let service = claude_keychain_service(config_dir.as_deref());
        match keychain::read_credentials(&service).await {
            Ok(Some(credentials)) => return Ok(Some(credentials)),
            Ok(None) => {}
            Err(warning) => return read_json(&file).map(Some).ok_or(warning),
        }
    }
    Ok(read_json(&file))
}

#[cfg(target_os = "macos")]
pub(crate) mod keychain {
    use super::*;
    use std::time::Duration;

    // An unanswered Keychain consent dialog blocks `security` indefinitely.
    const EXEC_TIMEOUT: Duration = Duration::from_secs(15);

    async fn exec(args: &[&str]) -> (bool, String) {
        // Absolute path: a PATH-planted `security` must never see secrets.
        let run = tokio::process::Command::new("/usr/bin/security")
            .args(args)
            .stdin(std::process::Stdio::null())
            .output();
        match tokio::time::timeout(EXEC_TIMEOUT, run).await {
            Ok(Ok(out)) => (
                out.status.success(),
                String::from_utf8_lossy(&out.stdout).to_string(),
            ),
            _ => (false, String::new()),
        }
    }

    pub(crate) fn account() -> String {
        std::env::var("USER").unwrap_or_else(|_| "unknown".into())
    }

    pub(crate) async fn item_exists(service: &str) -> bool {
        exec(&["find-generic-password", "-s", service]).await.0
    }

    pub(crate) async fn read_credentials(service: &str) -> Result<Option<Value>, String> {
        // This probe needs no authorization, so a later failure means access was denied.
        if !item_exists(service).await {
            return Ok(None);
        }
        let (ok, stdout) = exec(&["find-generic-password", "-s", service, "-w"]).await;
        if !ok {
            return Err(t!("macOS Keychain denied access to the Claude Code login").to_string());
        }
        serde_json::from_str(stdout.trim())
            .map(Some)
            .map_err(|_| t!("The Claude Code Keychain entry could not be read").to_string())
    }
}

pub(crate) fn claude_plan(org_type: Option<&str>, tier: Option<&str>) -> Option<String> {
    let base = match org_type {
        Some("claude_max") => "Max",
        Some("claude_pro") => "Pro",
        Some("claude_team") => "Team",
        Some("claude_enterprise") => "Enterprise",
        _ => return None,
    };
    let mult = tier.and_then(|t| {
        let stem = t.strip_suffix('x')?;
        let digits: String = stem
            .chars()
            .rev()
            .take_while(char::is_ascii_digit)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let preceded = stem.len() > digits.len()
            && stem.as_bytes().get(stem.len() - digits.len() - 1) == Some(&b'_');
        (!digits.is_empty() && preceded).then_some(digits)
    });
    Some(match mult {
        Some(mult) => format!("{base} {mult}×"),
        None => base.to_string(),
    })
}

fn claude_usage_windows(body: &Value) -> Option<PlanUsage> {
    let mut windows = Vec::new();
    for (key, label) in [("five_hour", t!("Session")), ("seven_day", t!("Week"))] {
        if let Some(w) = body.get(key)
            && let Some(utilization) = w.get("utilization").and_then(|v| v.as_f64())
        {
            windows.push(UsageWindow {
                label: label.to_string(),
                used_fraction: (utilization / 100.0) as f32,
                resets_at: parse_when(w.get("resets_at")),
            });
        }
    }
    (!windows.is_empty()).then_some(PlanUsage {
        windows,
        plan_label: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_harness::accounts::{Account, Stores, read_slot, slot_id_for};
    use std::sync::Mutex;

    fn stores(root: &Path, keychain: Option<FakeKeychain>) -> (Stores, ClaudeSlotBackend) {
        let backend = ClaudeSlotBackend {
            config_dir: root.join("claude"),
            config_file: root.join("claude.json"),
            keychain: keychain.map(|keychain| Box::new(keychain) as Box<dyn Keychain>),
        };
        (Stores::new(&root.join("data")), backend)
    }

    #[derive(Default)]
    struct FakeKeychainState {
        item: Option<String>,
        denied: bool,
    }

    #[derive(Clone, Default)]
    struct FakeKeychain(Arc<Mutex<FakeKeychainState>>);

    impl FakeKeychain {
        fn with_item(item: &Value) -> Self {
            let keychain = Self::default();
            keychain.0.lock().unwrap().item = Some(item.to_string());
            keychain
        }

        fn item(&self) -> Option<Value> {
            let state = self.0.lock().unwrap();
            state
                .item
                .as_deref()
                .map(|item| serde_json::from_str(item).unwrap())
        }
    }

    #[async_trait]
    impl Keychain for FakeKeychain {
        async fn has_item(&self) -> bool {
            self.0.lock().unwrap().item.is_some()
        }

        async fn read(&self) -> Result<Option<Value>, String> {
            let state = self.0.lock().unwrap();
            match (&state.item, state.denied) {
                (None, _) => Ok(None),
                (Some(_), true) => Err("denied".into()),
                (Some(item), false) => Ok(Some(serde_json::from_str(item).unwrap())),
            }
        }

        async fn write(&self, json: &str) -> Result<(), String> {
            self.0.lock().unwrap().item = Some(json.to_string());
            Ok(())
        }
    }

    fn claude_oauth(token: &str) -> Value {
        json!({
            "claudeAiOauth": {
                "accessToken": token,
                "refreshToken": format!("refresh-{token}"),
                "expiresAt": 4_102_444_800_000i64,
            }
        })
    }

    fn write_claude_identity(backend: &ClaudeSlotBackend, email: &str, uuid: &str) {
        std::fs::write(
            &backend.config_file,
            json!({
                "oauthAccount": {
                    "accountUuid": uuid,
                    "emailAddress": email,
                    "displayName": "Test User",
                    "organizationName": "Test Org",
                    "organizationType": "claude_max",
                    "organizationRateLimitTier": "default_claude_max_20x",
                },
                "userID": format!("user-{uuid}"),
                "projects": { "/keep/me": { "history": [] } },
            })
            .to_string(),
        )
        .unwrap();
    }

    fn write_claude_login(backend: &ClaudeSlotBackend, email: &str, uuid: &str, token: &str) {
        std::fs::create_dir_all(&backend.config_dir).unwrap();
        write_claude_identity(backend, email, uuid);
        std::fs::write(backend.credentials_file(), claude_oauth(token).to_string()).unwrap();
    }

    fn read_json_file(path: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    fn labels(accounts: &[Account]) -> Vec<(String, bool)> {
        let mut labels: Vec<(String, bool)> = accounts
            .iter()
            .map(|account| (account.label.clone(), account.active))
            .collect();
        labels.sort();
        labels
    }

    fn id_of(accounts: &[Account], label: &str) -> String {
        accounts
            .iter()
            .find(|account| account.label == label)
            .unwrap()
            .id
            .clone()
    }

    fn slot_count(stores: &Stores, backend: &impl CredentialSlotBackend) -> usize {
        std::fs::read_dir(stores.slots_dir_for_slug(backend.slug()))
            .unwrap()
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
            .count()
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[tokio::test]
    async fn an_unidentified_claude_login_is_never_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let (stores, backend) = stores(tmp.path(), None);
        write_claude_login(&backend, "alice@example.com", "uuid-alice", "token-alice");
        let alice_id = stores.list(&backend).await.unwrap()[0].id.clone();

        std::fs::write(&backend.config_file, json!({ "projects": {} }).to_string()).unwrap();
        std::fs::write(
            backend.credentials_file(),
            claude_oauth("token-unknown").to_string(),
        )
        .unwrap();
        let error = stores.activate(&backend, &alice_id).await.unwrap_err();
        assert!(error.contains("can't be backed up"), "{error}");
        let credentials = read_json_file(&backend.credentials_file());
        assert_eq!(credentials["claudeAiOauth"]["accessToken"], "token-unknown");
    }

    #[tokio::test]
    async fn claude_slot_swap_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let (stores, backend) = stores(tmp.path(), None);

        write_claude_login(&backend, "alice@example.com", "uuid-alice", "token-alice");
        let accounts = stores.list(&backend).await.unwrap();
        assert_eq!(
            labels(&accounts),
            vec![("alice@example.com".to_string(), true)]
        );
        assert_eq!(accounts[0].plan.as_deref(), Some("Max 20×"));
        let alice_id = accounts[0].id.clone();
        assert_eq!(alice_id.len(), 16);

        write_claude_login(&backend, "bob@example.com", "uuid-bob", "token-bob");
        let accounts = stores.list(&backend).await.unwrap();
        assert_eq!(
            labels(&accounts),
            vec![
                ("alice@example.com".to_string(), false),
                ("bob@example.com".to_string(), true),
            ]
        );
        assert_eq!(accounts[0].label, "alice@example.com", "creation order");

        stores.activate(&backend, &alice_id).await.unwrap();
        let accounts = stores.list(&backend).await.unwrap();
        assert_eq!(
            labels(&accounts),
            vec![
                ("alice@example.com".to_string(), true),
                ("bob@example.com".to_string(), false),
            ]
        );
        let credentials = read_json_file(&backend.credentials_file());
        assert_eq!(credentials["claudeAiOauth"]["accessToken"], "token-alice");
        let config = read_json_file(&backend.config_file);
        assert_eq!(config["oauthAccount"]["emailAddress"], "alice@example.com");
        assert_eq!(config["userID"], "user-uuid-alice");
        assert!(config["projects"]["/keep/me"].is_object());
        assert_eq!(slot_count(&stores, &backend), 2);
        #[cfg(unix)]
        {
            assert_eq!(mode(&backend.credentials_file()), 0o600);
            assert_eq!(mode(&stores.slots_dir_for_slug("claude-code")), 0o700);
        }

        std::fs::write(&backend.config_file, "{ definitely not json").unwrap();
        let bob_id = id_of(&accounts, "bob@example.com");
        assert!(stores.activate(&backend, &bob_id).await.is_err());
        assert_eq!(
            std::fs::read_to_string(&backend.config_file).unwrap(),
            "{ definitely not json"
        );
        let credentials = read_json_file(&backend.credentials_file());
        assert_eq!(
            credentials["claudeAiOauth"]["accessToken"], "token-alice",
            "a refused switch writes nothing"
        );
    }

    #[tokio::test]
    async fn claude_account_switch_keeps_live_mcp_oauth() {
        let tmp = tempfile::tempdir().unwrap();
        let (stores, backend) = stores(tmp.path(), None);
        let credentials_file = backend.credentials_file();

        write_claude_login(&backend, "alice@example.com", "uuid-alice", "token-alice");
        std::fs::write(
            &credentials_file,
            json!({
                "claudeAiOauth": { "accessToken": "token-alice" },
                "mcpOAuth": { "github": { "accessToken": "stale-github" } },
                "pluginSecrets": { "old": true },
                "trustedDeviceToken": "alice-device",
            })
            .to_string(),
        )
        .unwrap();
        let accounts = stores.list(&backend).await.unwrap();
        let alice_id = id_of(&accounts, "alice@example.com");

        write_claude_login(&backend, "bob@example.com", "uuid-bob", "token-bob");
        std::fs::write(
            &credentials_file,
            json!({
                "claudeAiOauth": { "accessToken": "token-bob" },
                "mcpOAuth": { "github": { "accessToken": "live-github" } },
                "pluginSecrets": { "live": true },
                "trustedDeviceToken": "bob-device",
            })
            .to_string(),
        )
        .unwrap();

        stores.activate(&backend, &alice_id).await.unwrap();

        let credentials = read_json_file(&credentials_file);
        assert_eq!(credentials["claudeAiOauth"]["accessToken"], "token-alice");
        assert_eq!(credentials["trustedDeviceToken"], "alice-device");
        assert_eq!(
            credentials["mcpOAuth"]["github"]["accessToken"],
            "live-github"
        );
        assert_eq!(credentials["pluginSecrets"]["live"], true);
        assert!(credentials["pluginSecrets"].get("old").is_none());

        let bob_slot = read_slot(
            &stores
                .slot_file("claude-code", &slot_id_for("claude-code", "uuid-bob"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            bob_slot.credentials["claudeAiOauth"]["accessToken"], "token-bob",
            "the replaced login was backed up before the switch"
        );
    }

    #[tokio::test]
    async fn claude_account_switch_keeps_mcp_when_target_slot_has_none() {
        let tmp = tempfile::tempdir().unwrap();
        let (stores, backend) = stores(tmp.path(), None);
        let credentials_file = backend.credentials_file();

        write_claude_login(&backend, "alice@example.com", "uuid-alice", "token-alice");
        let accounts = stores.list(&backend).await.unwrap();
        let alice_id = accounts[0].id.clone();

        write_claude_login(&backend, "bob@example.com", "uuid-bob", "token-bob");
        std::fs::write(
            &credentials_file,
            json!({
                "claudeAiOauth": { "accessToken": "token-bob" },
                "mcpOAuth": { "linear": { "accessToken": "live-linear" } },
            })
            .to_string(),
        )
        .unwrap();

        stores.activate(&backend, &alice_id).await.unwrap();

        let credentials = read_json_file(&credentials_file);
        assert_eq!(credentials["claudeAiOauth"]["accessToken"], "token-alice");
        assert_eq!(
            credentials["mcpOAuth"]["linear"]["accessToken"],
            "live-linear"
        );
    }

    #[tokio::test]
    async fn claude_keychain_wins_over_a_stale_file_and_receives_the_switch() {
        let tmp = tempfile::tempdir().unwrap();
        let keychain = FakeKeychain::with_item(&claude_oauth("token-alice"));
        let (stores, backend) = stores(tmp.path(), Some(keychain.clone()));
        std::fs::create_dir_all(&backend.config_dir).unwrap();
        std::fs::write(
            backend.credentials_file(),
            claude_oauth("stale").to_string(),
        )
        .unwrap();
        write_claude_identity(&backend, "alice@example.com", "uuid-alice");
        let accounts = stores.list(&backend).await.unwrap();
        let alice_id = accounts[0].id.clone();
        let request = stores.usage_request(&backend, &alice_id).await.unwrap();
        assert!(
            request
                .headers
                .contains(&("Authorization", "Bearer token-alice".to_string()))
        );

        keychain.0.lock().unwrap().item = Some(claude_oauth("token-bob").to_string());
        write_claude_identity(&backend, "bob@example.com", "uuid-bob");
        stores.activate(&backend, &alice_id).await.unwrap();
        assert_eq!(
            keychain.item().unwrap()["claudeAiOauth"]["accessToken"],
            "token-alice"
        );
        assert_eq!(
            read_json_file(&backend.credentials_file())["claudeAiOauth"]["accessToken"],
            "stale",
            "the fallback file is left alone while the Keychain holds the login"
        );
    }

    #[tokio::test]
    async fn a_denied_keychain_lists_the_login_but_never_snapshots_or_switches() {
        let tmp = tempfile::tempdir().unwrap();
        let keychain = FakeKeychain::with_item(&claude_oauth("token-alice"));
        let (stores, backend) = stores(tmp.path(), Some(keychain.clone()));
        write_claude_login(&backend, "alice@example.com", "uuid-alice", "token-alice");
        let alice_id = stores.list(&backend).await.unwrap()[0].id.clone();

        keychain.0.lock().unwrap().item = Some(claude_oauth("token-bob").to_string());
        keychain.0.lock().unwrap().denied = true;
        std::fs::write(
            backend.credentials_file(),
            claude_oauth("stale").to_string(),
        )
        .unwrap();
        write_claude_identity(&backend, "bob@example.com", "uuid-bob");
        let accounts = stores.list(&backend).await.unwrap();
        assert_eq!(
            labels(&accounts),
            vec![
                ("alice@example.com".to_string(), false),
                ("bob@example.com".to_string(), true),
            ]
        );
        assert_eq!(slot_count(&stores, &backend), 1);
        let bob_id = id_of(&accounts, "bob@example.com");
        assert_eq!(
            stores
                .usage_request(&backend, &bob_id)
                .await
                .err()
                .as_deref(),
            Some("denied")
        );

        assert!(stores.activate(&backend, &alice_id).await.is_err());
        assert_eq!(
            keychain.item().unwrap()["claudeAiOauth"]["accessToken"],
            "token-bob"
        );
    }

    #[tokio::test]
    async fn remove_guards_and_removes_saved_slots_only() {
        let tmp = tempfile::tempdir().unwrap();
        let (stores, backend) = stores(tmp.path(), None);
        write_claude_login(&backend, "alice@example.com", "uuid-alice", "token-alice");
        let alice_id = stores.list(&backend).await.unwrap()[0].id.clone();

        assert!(stores.remove(&backend, "../../evil").await.is_err());
        assert!(stores.remove(&backend, "ABCDEF0123456789").await.is_err());
        assert!(
            stores.remove(&backend, &alice_id).await.is_err(),
            "the live login is never removed"
        );

        write_claude_login(&backend, "bob@example.com", "uuid-bob", "token-bob");
        stores.remove(&backend, &alice_id).await.unwrap();
        let accounts = stores.list(&backend).await.unwrap();
        assert_eq!(
            labels(&accounts),
            vec![("bob@example.com".to_string(), true)]
        );
        assert!(
            read_json_file(&backend.config_file)
                .get("oauthAccount")
                .is_some()
        );
        assert!(
            read_json_file(&backend.credentials_file())
                .get("claudeAiOauth")
                .is_some()
        );
    }

    #[test]
    fn compose_claude_credentials_live_mcp_wins_over_stale_slot() {
        let target = json!({
            "claudeAiOauth": { "accessToken": "alice" },
            "trustedDeviceToken": "alice-device",
            "mcpOAuth": { "github": { "accessToken": "stale" } },
            "pluginSecrets": { "old": true },
        });
        let live = json!({
            "claudeAiOauth": { "accessToken": "bob" },
            "trustedDeviceToken": "bob-device",
            "mcpOAuth": { "github": { "accessToken": "live" } },
            "pluginSecrets": { "live": true },
        });
        let composed = compose_claude_credentials(&target, Some(&live));
        assert_eq!(composed["claudeAiOauth"]["accessToken"], "alice");
        assert_eq!(composed["trustedDeviceToken"], "alice-device");
        assert_eq!(composed["mcpOAuth"]["github"]["accessToken"], "live");
        assert_eq!(composed["pluginSecrets"]["live"], true);
        assert!(composed["pluginSecrets"].get("old").is_none());
    }

    #[test]
    fn compose_claude_credentials_does_not_resurrect_absent_live_mcp() {
        let target = json!({
            "claudeAiOauth": { "accessToken": "alice" },
            "mcpOAuth": { "github": { "accessToken": "stale" } },
        });
        let live = json!({ "claudeAiOauth": { "accessToken": "bob" } });
        let composed = compose_claude_credentials(&target, Some(&live));
        assert_eq!(composed["claudeAiOauth"]["accessToken"], "alice");
        assert!(composed.get("mcpOAuth").is_none());
    }

    #[test]
    fn compose_claude_credentials_passthrough_without_live_or_oauth() {
        let target = json!({
            "claudeAiOauth": { "accessToken": "alice" },
            "mcpOAuth": { "github": { "accessToken": "slot" } },
        });
        assert_eq!(compose_claude_credentials(&target, None), target);

        let api_key = json!({ "apiKey": "sk-x" });
        let live = json!({
            "claudeAiOauth": { "accessToken": "bob" },
            "mcpOAuth": { "github": { "accessToken": "live" } },
        });
        assert_eq!(compose_claude_credentials(&api_key, Some(&live)), api_key);
    }

    #[test]
    fn claude_windows_parse_session_and_week() {
        let usage = claude_usage_windows(&json!({
            "five_hour": {"utilization": 42.0, "resets_at": "2026-10-04T18:00:00Z"},
            "seven_day": {"utilization": 7.5, "resets_at": null}
        }))
        .unwrap();
        assert_eq!(usage.windows.len(), 2);
        assert_eq!(usage.windows[0].label, "Session");
        assert!((usage.windows[0].used_fraction - 0.42).abs() < 1e-6);
        assert!(usage.windows[0].resets_at.is_some());
        assert_eq!(usage.windows[1].label, "Week");
        assert!((usage.used_fraction().unwrap() - 0.42).abs() < 1e-6);
    }

    #[test]
    fn claude_plans_include_tier_multipliers() {
        assert_eq!(
            claude_plan(Some("claude_max"), Some("default_claude_max_20x")).as_deref(),
            Some("Max 20×")
        );
        assert_eq!(
            claude_plan(Some("claude_pro"), None).as_deref(),
            Some("Pro")
        );
        assert_eq!(claude_plan(Some("other"), None), None);
    }

    #[test]
    fn relocated_config_dirs_get_their_own_keychain_service() {
        assert_eq!(claude_keychain_service(None), "Claude Code-credentials");
        let relocated = claude_keychain_service(Some(Path::new("/tmp/claude")));
        assert!(relocated.starts_with("Claude Code-credentials-"));
        assert_eq!(relocated.len(), "Claude Code-credentials-".len() + 8);
    }
}
