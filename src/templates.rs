use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxTemplate {
    /// Unique template identifier (e.g. `debian`, `ubuntu`, `alpine`)
    pub id: String,
    /// Human-readable description
    pub description: String,
    /// Container image reference (e.g. `debian:trixie-slim`)
    pub image: String,
    /// Default working directory inside containers created from this template
    #[serde(default = "default_workdir")]
    pub default_workdir: String,
    /// Default command used to keep the sandbox alive
    #[serde(default = "default_cmd")]
    pub default_cmd: Vec<String>,
    /// Key runtimes/tools expected in the template
    #[serde(default)]
    pub tools: Vec<String>,
}

fn default_workdir() -> String {
    "/workspace".into()
}

fn default_cmd() -> Vec<String> {
    vec!["sleep".into(), "infinity".into()]
}

#[derive(Debug, Clone)]
pub struct TemplateRegistry {
    templates: Vec<SandboxTemplate>,
    default_template: String,
}

#[derive(Debug, Clone)]
pub struct ResolvedTemplate {
    pub image: String,
    pub template_id: String,
    pub default_workdir: Option<String>,
    pub default_cmd: Option<Vec<String>>,
}

impl TemplateRegistry {
    pub fn load(
        default_template: &str,
        default_workdir: &str,
        templates_file: Option<&Path>,
    ) -> Result<Self> {
        let mut templates = builtin_templates(default_workdir);

        if let Some(path) = templates_file {
            let raw = std::fs::read_to_string(path)
                .with_context(|| format!("failed to read templates file {}", path.display()))?;
            let overrides: Vec<SandboxTemplate> = serde_json::from_str(&raw)
                .with_context(|| format!("invalid JSON in templates file {}", path.display()))?;
            for tpl in overrides {
                if let Some(existing) = templates.iter_mut().find(|t| t.id == tpl.id) {
                    *existing = tpl;
                } else {
                    templates.push(tpl);
                }
            }
        }

        Ok(Self {
            templates,
            default_template: default_template.to_string(),
        })
    }

    pub fn list(&self) -> &[SandboxTemplate] {
        &self.templates
    }

    pub fn default_id(&self) -> &str {
        &self.default_template
    }

    pub fn get(&self, id: &str) -> Option<&SandboxTemplate> {
        self.templates.iter().find(|t| t.id == id)
    }

    /// Resolve image, template id, and defaults from optional `template` / `image`.
    pub fn resolve(&self, template: Option<&str>, image: Option<&str>) -> Result<ResolvedTemplate> {
        if let Some(img) = image.map(str::trim).filter(|s| !s.is_empty()) {
            let tpl_label = template
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("custom")
                .to_string();
            return Ok(ResolvedTemplate {
                image: img.to_string(),
                template_id: tpl_label,
                default_workdir: None,
                default_cmd: None,
            });
        }

        let id = template
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.default_template);

        let tpl = self.get(id).ok_or_else(|| {
            let available = self
                .templates
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            anyhow!("unknown template '{id}'. Available templates: {available}")
        })?;

        Ok(ResolvedTemplate {
            image: tpl.image.clone(),
            template_id: tpl.id.clone(),
            default_workdir: Some(tpl.default_workdir.clone()),
            default_cmd: Some(tpl.default_cmd.clone()),
        })
    }
}

/// Starter templates backed by standard upstream OCI images.
/// Users can override or extend these via `SANDBOX_TEMPLATES_FILE` or pass any custom `image`.
fn builtin_templates(default_workdir: &str) -> Vec<SandboxTemplate> {
    let wd = default_workdir.to_string();
    vec![
        SandboxTemplate {
            id: "debian".into(),
            description: "Official Debian Trixie Slim base image.".into(),
            image: "debian:trixie-slim".into(),
            default_workdir: wd.clone(),
            default_cmd: default_cmd(),
            tools: vec!["bash", "apt", "coreutils"]
                .into_iter()
                .map(Into::into)
                .collect(),
        },
        SandboxTemplate {
            id: "ubuntu".into(),
            description: "Official Ubuntu 24.04 LTS base image.".into(),
            image: "ubuntu:24.04".into(),
            default_workdir: wd.clone(),
            default_cmd: default_cmd(),
            tools: vec!["bash", "apt", "coreutils"]
                .into_iter()
                .map(Into::into)
                .collect(),
        },
        SandboxTemplate {
            id: "alpine".into(),
            description: "Official Alpine 3.21 minimal base image.".into(),
            image: "alpine:3.21".into(),
            default_workdir: wd,
            default_cmd: default_cmd(),
            tools: vec!["sh", "apk", "busybox"]
                .into_iter()
                .map(Into::into)
                .collect(),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_builtin_and_custom() {
        let reg = TemplateRegistry::load("debian", "/workspace", None).unwrap();

        let r = reg.resolve(None, None).unwrap();
        assert_eq!(r.image, "debian:trixie-slim");
        assert_eq!(r.template_id, "debian");
        assert_eq!(r.default_workdir.as_deref(), Some("/workspace"));

        let r = reg.resolve(Some("ubuntu"), None).unwrap();
        assert_eq!(r.image, "ubuntu:24.04");
        assert_eq!(r.template_id, "ubuntu");

        let r = reg.resolve(None, Some("archlinux:latest")).unwrap();
        assert_eq!(r.image, "archlinux:latest");
        assert_eq!(r.template_id, "custom");
        assert!(r.default_workdir.is_none());

        assert!(reg.resolve(Some("nonexistent"), None).is_err());
    }
}
