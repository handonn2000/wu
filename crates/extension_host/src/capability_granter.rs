use std::sync::Arc;

use anyhow::{Result, bail};
use extension::{ExtensionCapability, ExtensionManifest};
use url::Url;

pub struct CapabilityGranter {
    granted_capabilities: Vec<ExtensionCapability>,
    manifest: Arc<ExtensionManifest>,
}

impl CapabilityGranter {
    pub fn new(
        granted_capabilities: Vec<ExtensionCapability>,
        manifest: Arc<ExtensionManifest>,
    ) -> Self {
        Self {
            granted_capabilities,
            manifest,
        }
    }

    pub fn grant_exec(
        &self,
        desired_command: &str,
        desired_args: &[impl AsRef<str> + std::fmt::Debug],
    ) -> Result<()> {
        self.manifest.allow_exec(desired_command, desired_args)?;

        let is_allowed = self
            .granted_capabilities
            .iter()
            .any(|capability| match capability {
                ExtensionCapability::ProcessExec(capability) => {
                    capability.allows(desired_command, desired_args)
                }
                _ => false,
            });

        if !is_allowed {
            bail!(
                "capability for process:exec {desired_command} {desired_args:?} is not granted by the extension host",
            );
        }

        Ok(())
    }

    pub fn grant_acp_launch(&self, command: &str, args: &[String]) -> Result<()> {
        anyhow::ensure!(
            std::path::Path::new(command).is_absolute(),
            "extension ACP launch requires an absolute executable path"
        );
        self.manifest.allow_exec(command, args)?;

        // The default process grant matches every executable. Starting an agent requires an
        // executable-specific host grant because it can continue running outside Wasmtime.
        if !self.granted_capabilities.iter().any(|capability| {
            matches!(capability, ExtensionCapability::ProcessExec(exec)
                    if exec.command == command && exec.allows(command, args))
        }) {
            bail!(
                "extension ACP agent needs an executable-specific process:exec grant for {command}"
            );
        }
        Ok(())
    }

    pub fn grant_download_file(&self, desired_url: &Url) -> Result<()> {
        let is_allowed = self
            .granted_capabilities
            .iter()
            .any(|capability| match capability {
                ExtensionCapability::DownloadFile(capability) => capability.allows(desired_url),
                _ => false,
            });

        if !is_allowed {
            bail!(
                "capability for download_file {desired_url} is not granted by the extension host",
            );
        }

        Ok(())
    }

    pub fn grant_npm_install_package(&self, package_name: &str) -> Result<()> {
        let is_allowed = self
            .granted_capabilities
            .iter()
            .any(|capability| match capability {
                ExtensionCapability::NpmInstallPackage(capability) => {
                    capability.allows(package_name)
                }
                _ => false,
            });

        if !is_allowed {
            bail!("capability for npm:install {package_name} is not granted by the extension host",);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use extension::{ProcessExecCapability, SchemaVersion};

    use super::*;

    fn extension_manifest() -> ExtensionManifest {
        ExtensionManifest {
            id: "test".into(),
            name: "Test".to_string(),
            version: "1.0.0".into(),
            schema_version: SchemaVersion::ZERO,
            description: None,
            repository: None,
            authors: vec![],
            lib: Default::default(),
            themes: vec![],
            icon_themes: vec![],
            languages: vec![],
            grammars: BTreeMap::default(),
            language_servers: BTreeMap::default(),
            snippets: None,
            capabilities: vec![],
            debug_adapters: Default::default(),
            debug_locators: Default::default(),
            language_model_providers: BTreeMap::default(),
            agent: Default::default(),
        }
    }

    #[test]
    fn test_grant_exec() {
        let manifest = Arc::new(ExtensionManifest {
            capabilities: vec![ExtensionCapability::ProcessExec(ProcessExecCapability {
                command: "ls".to_string(),
                args: vec!["-la".to_string()],
            })],
            ..extension_manifest()
        });

        // It returns an error when the extension host has no granted capabilities.
        let granter = CapabilityGranter::new(Vec::new(), manifest.clone());
        assert!(granter.grant_exec("ls", &["-la"]).is_err());

        // It succeeds when the extension host has the exact capability.
        let granter = CapabilityGranter::new(
            vec![ExtensionCapability::ProcessExec(ProcessExecCapability {
                command: "ls".to_string(),
                args: vec!["-la".to_string()],
            })],
            manifest.clone(),
        );
        assert!(granter.grant_exec("ls", &["-la"]).is_ok());

        // It succeeds when the extension host has a wildcard capability.
        let granter = CapabilityGranter::new(
            vec![ExtensionCapability::ProcessExec(ProcessExecCapability {
                command: "*".to_string(),
                args: vec!["**".to_string()],
            })],
            manifest,
        );
        assert!(granter.grant_exec("ls", &["-la"]).is_ok());
    }

    #[test]
    fn acp_launch_requires_an_executable_specific_host_grant() {
        let executable = if cfg!(windows) {
            "C:\\test-agent.exe"
        } else {
            "/test-agent"
        };
        let args = vec!["acp".to_string()];
        let grant = ExtensionCapability::ProcessExec(ProcessExecCapability {
            command: executable.into(),
            args: args.clone(),
        });
        let manifest = Arc::new(ExtensionManifest {
            capabilities: vec![grant.clone()],
            ..extension_manifest()
        });
        let wildcard = ExtensionCapability::ProcessExec(ProcessExecCapability {
            command: "*".into(),
            args: vec!["**".into()],
        });
        assert!(
            CapabilityGranter::new(vec![wildcard], manifest.clone())
                .grant_acp_launch(executable, &args)
                .is_err()
        );
        let granter = CapabilityGranter::new(vec![grant.clone()], manifest);
        assert!(granter.grant_acp_launch(executable, &args).is_ok());
        assert!(granter.grant_acp_launch(executable, &[]).is_err());
        assert!(
            CapabilityGranter::new(vec![grant], Arc::new(extension_manifest()))
                .grant_acp_launch(executable, &args)
                .is_err()
        );
    }
}
