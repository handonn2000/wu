//! Never refresh tokens, and never write Codex's credential store outside `activate`.

use std::path::PathBuf;
use std::sync::Arc;

use agent_harness::accounts::{
    CredentialSlotBackend, Detected, ManagedAccountQuotaProvider, Profile, Slot, create_dir_all,
    hex, jwt_claims, read_json, str_field, write_file_atomic,
};
use agent_harness::usage::{PlanUsage, UsageRequest, UsageWindow, env_dir, parse_when};
use agent_harness::{AccountQuotaProvider, AgentProfileId};
use async_trait::async_trait;
use i18n::t;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::CODEX_PROFILE_ID;

static BACKEND_PROFILE_ID: AgentProfileId = CODEX_PROFILE_ID;

pub const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";

pub fn codex_quota_provider() -> Arc<dyn AccountQuotaProvider> {
    Arc::new(ManagedAccountQuotaProvider::new(
        CODEX_PROFILE_ID,
        CodexSlotBackend::locate,
    ))
}

pub struct CodexSlotBackend {
    codex_home: PathBuf,
}

impl CodexSlotBackend {
    fn locate() -> Result<Self, String> {
        let home = agent_harness::executable::home_dir()
            .ok_or_else(|| t!("Couldn't find your home directory").to_string())?;
        Ok(Self {
            codex_home: env_dir("CODEX_HOME").unwrap_or_else(|| home.join(".codex")),
        })
    }

    fn codex_auth_file(&self) -> PathBuf {
        self.codex_home.join("auth.json")
    }

    fn detect_codex(&self) -> Option<Detected> {
        read_json(&self.codex_auth_file()).and_then(parse_codex_auth)
    }

    fn activate_codex(&self, slot: &Slot) -> Result<(), String> {
        create_dir_all(&self.codex_home)?;
        let json = serde_json::to_string_pretty(&slot.credentials).map_err(|error| {
            t!("Couldn't serialize the Codex login: {error}", error = error).to_string()
        })?;
        write_file_atomic(&self.codex_auth_file(), json.as_bytes(), true)
    }
}

#[async_trait]
impl CredentialSlotBackend for CodexSlotBackend {
    fn profile_id(&self) -> &AgentProfileId {
        &BACKEND_PROFILE_ID
    }

    fn slug(&self) -> &str {
        "codex"
    }

    fn live_account_key(&self) -> Option<String> {
        self.detect_codex().map(|live| live.account_key)
    }

    async fn detect_live(&self) -> Option<Detected> {
        self.detect_codex()
    }

    async fn guard_unidentified_live_login(&self) -> Result<(), String> {
        if self.codex_auth_file().exists() {
            return Err(
                t!("Codex's auth.json holds a login that couldn't be read, so it can't be backed up. Not switching.")
                    .to_string(),
            );
        }
        Ok(())
    }

    async fn activate_slot(&self, slot: &Slot) -> Result<(), String> {
        self.activate_codex(slot)
    }

    fn slot_usage_request(&self, slot: &Slot) -> Result<UsageRequest, String> {
        codex_usage_request(&slot.credentials)
    }

    async fn live_usage_request(&self) -> Result<UsageRequest, String> {
        codex_live_usage_request().await
    }
}

fn parse_codex_auth(auth: Value) -> Option<Detected> {
    if let Some(id_token) = auth
        .get("tokens")
        .and_then(|tokens| tokens.get("id_token"))
        .and_then(Value::as_str)
    {
        let claims = jwt_claims(id_token).unwrap_or_else(|| json!({}));
        let openai = claims
            .get("https://api.openai.com/auth")
            .cloned()
            .unwrap_or_default();
        let email = str_field(&claims, "email")?;
        // Team seats share a workspace id, so the user id keeps teammates apart.
        let workspace = str_field(&openai, "chatgpt_account_id");
        let user = str_field(&openai, "chatgpt_user_id").or_else(|| str_field(&openai, "user_id"));
        let account_key = match (user, workspace) {
            (Some(user), Some(workspace)) => format!("{user}::{workspace}"),
            (None, Some(workspace)) => workspace,
            _ => email.clone(),
        };
        return Some(Detected {
            account_key,
            profile: Profile {
                email,
                display_name: str_field(&claims, "name"),
                organization: None,
                plan: codex_plan(str_field(&openai, "chatgpt_plan_type").as_deref()),
            },
            credentials: Ok(Some(auth)),
            identity: None,
        });
    }
    let api_key = str_field(&auth, "OPENAI_API_KEY")?;
    let digest = Sha256::digest(api_key.as_bytes());
    let tail_start = api_key
        .char_indices()
        .rev()
        .nth(3)
        .map_or(0, |(index, _)| index);
    let tail = &api_key[tail_start..];
    Some(Detected {
        account_key: format!("api-key:{}", hex(&digest[..6])),
        profile: Profile {
            email: format!("API key ·…{tail}"),
            display_name: None,
            organization: None,
            plan: Some("API key".into()),
        },
        credentials: Ok(Some(auth)),
        identity: None,
    })
}

pub async fn codex_live_usage_request() -> Result<UsageRequest, String> {
    let auth = read_json(&codex_home().join("auth.json"))
        .ok_or_else(|| t!("Sign in to Codex to see usage").to_string())?;
    codex_usage_request(&auth)
}

fn codex_usage_request(auth: &Value) -> Result<UsageRequest, String> {
    let Some(tokens) = auth.get("tokens") else {
        return Err(if str_field(auth, "OPENAI_API_KEY").is_some() {
            t!("Usage isn't reported for API keys").to_string()
        } else {
            t!("Sign in to Codex to see usage").to_string()
        });
    };
    let access_token = str_field(tokens, "access_token")
        .ok_or_else(|| t!("Sign in to Codex to see usage").to_string())?;
    Ok(UsageRequest::new(
        CODEX_USAGE_URL,
        vec![
            ("Authorization", format!("Bearer {access_token}")),
            (
                "chatgpt-account-id",
                str_field(tokens, "account_id").unwrap_or_default(),
            ),
        ],
        None,
        codex_usage_snapshot,
    ))
}

fn codex_home() -> PathBuf {
    env_dir("CODEX_HOME")
        .unwrap_or_else(|| agent_harness::executable::home_or_current_dir().join(".codex"))
}

fn codex_plan(plan: Option<&str>) -> Option<String> {
    let plan = plan?;
    let mut chars = plan.chars();
    let first = chars.next()?;
    Some(format!(
        "ChatGPT {}{}",
        first.to_uppercase(),
        chars.as_str()
    ))
}

fn codex_window_label(span_seconds: i64) -> i18n::SharedString {
    const DAY: i64 = 86_400;
    if span_seconds >= 28 * DAY {
        t!("Month")
    } else if span_seconds >= 5 * DAY {
        t!("Week")
    } else {
        t!("Session")
    }
}

fn codex_usage_snapshot(body: &Value) -> Option<PlanUsage> {
    let rl = body.get("rate_limit")?;
    let mut windows = Vec::new();
    for key in ["primary_window", "secondary_window"] {
        if let Some(w) = rl.get(key)
            && let Some(used) = w.get("used_percent").and_then(|v| v.as_f64())
        {
            let span = w
                .get("limit_window_seconds")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            windows.push(UsageWindow {
                label: codex_window_label(span).to_string(),
                used_fraction: (used / 100.0) as f32,
                resets_at: parse_when(w.get("reset_at")),
            });
        }
    }
    if windows.is_empty() {
        return None;
    }
    Some(PlanUsage {
        windows,
        plan_label: codex_plan(str_field(body, "plan_type").as_deref()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_harness::accounts::{Account, Stores};
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as BASE64_URL;
    use std::path::Path;

    fn stores(root: &Path) -> (Stores, CodexSlotBackend) {
        let backend = CodexSlotBackend {
            codex_home: root.join("codex"),
        };
        (Stores::new(&root.join("data")), backend)
    }

    fn id_token(email: &str, openai: Value) -> String {
        let header = BASE64_URL.encode(br#"{"alg":"none"}"#);
        let payload = BASE64_URL.encode(
            json!({
                "email": email,
                "name": "Codex User",
                "https://api.openai.com/auth": openai,
            })
            .to_string(),
        );
        format!("{header}.{payload}.x")
    }

    fn write_codex_auth(backend: &CodexSlotBackend, auth: Value) {
        std::fs::create_dir_all(&backend.codex_home).unwrap();
        std::fs::write(backend.codex_auth_file(), auth.to_string()).unwrap();
    }

    fn write_codex_login(backend: &CodexSlotBackend, email: &str, account_id: &str) {
        write_codex_auth(
            backend,
            json!({
                "tokens": {
                    "id_token": id_token(email, json!({
                        "chatgpt_account_id": account_id,
                        "chatgpt_plan_type": "plus",
                    })),
                    "access_token": format!("at-{account_id}"),
                    "account_id": account_id,
                }
            }),
        );
    }

    fn write_codex_team_login(
        backend: &CodexSlotBackend,
        email: &str,
        user_id: &str,
        workspace_id: &str,
    ) {
        write_codex_auth(
            backend,
            json!({
                "tokens": {
                    "id_token": id_token(email, json!({
                        "chatgpt_account_id": workspace_id,
                        "chatgpt_user_id": user_id,
                        "chatgpt_plan_type": "team",
                    })),
                    "access_token": format!("at-{user_id}"),
                    "account_id": workspace_id,
                }
            }),
        );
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

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[tokio::test]
    async fn codex_slot_swap_and_api_key_detection() {
        let tmp = tempfile::tempdir().unwrap();
        let (stores, backend) = stores(tmp.path());

        write_codex_login(&backend, "carol@example.com", "acct-carol");
        let accounts = stores.list(&backend).await.unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].label, "carol@example.com");
        assert_eq!(accounts[0].plan.as_deref(), Some("ChatGPT Plus"));
        assert!(accounts[0].active);
        let carol_id = accounts[0].id.clone();

        write_codex_login(&backend, "dave@example.com", "acct-dave");
        stores.activate(&backend, &carol_id).await.unwrap();
        let accounts = stores.list(&backend).await.unwrap();
        assert_eq!(
            labels(&accounts),
            vec![
                ("carol@example.com".to_string(), true),
                ("dave@example.com".to_string(), false),
            ]
        );
        let auth = read_json_file(&backend.codex_auth_file());
        assert_eq!(auth["tokens"]["account_id"], "acct-carol");
        #[cfg(unix)]
        assert_eq!(mode(&backend.codex_auth_file()), 0o600);

        let dave_id = id_of(&accounts, "dave@example.com");
        let request = stores.usage_request(&backend, &dave_id).await.unwrap();
        assert!(
            request
                .headers
                .contains(&("Authorization", "Bearer at-acct-dave".to_string()))
        );
        assert!(
            request
                .headers
                .contains(&("chatgpt-account-id", "acct-dave".to_string()))
        );

        write_codex_auth(
            &backend,
            json!({ "OPENAI_API_KEY": "sk-test-12345678abcd" }),
        );
        let accounts = stores.list(&backend).await.unwrap();
        let key_account = accounts.iter().find(|account| account.active).unwrap();
        assert_eq!(key_account.plan.as_deref(), Some("API key"));
        assert_eq!(key_account.label, "API key ·…abcd");
        assert_eq!(
            stores
                .usage_request(&backend, &key_account.id)
                .await
                .err()
                .as_deref(),
            Some("Usage isn't reported for API keys")
        );
    }

    #[tokio::test]
    async fn codex_team_seats_are_distinct() {
        let tmp = tempfile::tempdir().unwrap();
        let (stores, backend) = stores(tmp.path());
        write_codex_team_login(&backend, "erin@team.com", "user-erin", "ws-team");
        stores.list(&backend).await.unwrap();
        write_codex_team_login(&backend, "finn@team.com", "user-finn", "ws-team");
        let accounts = stores.list(&backend).await.unwrap();
        assert_eq!(
            labels(&accounts),
            vec![
                ("erin@team.com".to_string(), false),
                ("finn@team.com".to_string(), true),
            ]
        );
    }

    #[tokio::test]
    async fn an_unrecognized_codex_login_is_never_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let (stores, backend) = stores(tmp.path());
        write_codex_login(&backend, "carol@example.com", "acct-carol");
        let carol_id = stores.list(&backend).await.unwrap()[0].id.clone();
        write_codex_auth(&backend, json!({ "something": "else" }));
        assert!(stores.activate(&backend, &carol_id).await.is_err());
        assert_eq!(
            read_json_file(&backend.codex_auth_file()),
            json!({ "something": "else" })
        );
    }

    #[test]
    fn codex_windows_label_by_span_and_carry_the_plan() {
        let usage = codex_usage_snapshot(&json!({
            "plan_type": "plus",
            "rate_limit": {
                "primary_window": {"used_percent": 12, "limit_window_seconds": 18000, "reset_at": 1790000000},
                "secondary_window": {"used_percent": 80, "limit_window_seconds": 604800}
            }
        }))
        .unwrap();
        assert_eq!(usage.plan_label.as_deref(), Some("ChatGPT Plus"));
        assert_eq!(usage.windows[0].label, "Session");
        assert_eq!(usage.windows[1].label, "Week");
        assert!((usage.used_fraction().unwrap() - 0.8).abs() < 1e-6);
        assert_eq!(codex_window_label(2_592_000), "Month");
    }
}
