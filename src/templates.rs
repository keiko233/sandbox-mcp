use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxTemplate {
    /// Unique template identifier (e.g. `debian-slim`, `debian-dev`)
    pub id: String,
    /// Human-readable description
    pub description: String,
    /// Docker image reference (e.g. `ghcr.io/org/sandbox-mcp/debian-dev:latest`)
    pub image: String,
    /// Default working directory inside containers created from this template
    #[serde(default = "default_workdir")]
    pub default_workdir: String,
    /// Default command used to keep the sandbox alive
    #[serde(default = "default_cmd")]
    pub default_cmd: Vec<String>,
    /// Key preinstalled runtimes/tools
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
        image_prefix: &str,
        image_tag: &str,
        default_template: &str,
        default_workdir: &str,
        templates_file: Option<&Path>,
    ) -> Result<Self> {
        let mut templates = builtin_templates(image_prefix, image_tag, default_workdir);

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

fn image_ref(prefix: &str, name: &str, tag: &str) -> String {
    let prefix = prefix.trim_end_matches('/');
    let tag = if tag.is_empty() { "latest" } else { tag };
    format!("{prefix}/{name}:{tag}")
}

fn builtin_templates(prefix: &str, tag: &str, default_workdir: &str) -> Vec<SandboxTemplate> {
    let wd = default_workdir.to_string();
    vec![
        SandboxTemplate {
            id: "debian-slim".into(),
            description: "Minimal Debian Trixie Slim sandbox for lightweight shell & scripting tasks.".into(),
            image: image_ref(prefix, "debian-slim", tag),
            default_workdir: wd.clone(),
            default_cmd: default_cmd(),
            tools: vec!["bash", "coreutils", "curl", "git", "jq", "less", "procps"]
                .into_iter()
                .map(Into::into)
                .collect(),
        },
        SandboxTemplate {
            id: "debian-dev".into(),
            description: "General-purpose Debian Trixie dev sandbox with Node.js 26, pnpm, Python 3, uv, and common CLI/build tools.".into(),
            image: image_ref(prefix, "debian-dev", tag),
            default_workdir: wd.clone(),
            default_cmd: default_cmd(),
            tools: vec![
                "bash",
                "build-essential",
                "curl",
                "wget",
                "git",
                "jq",
                "node",
                "npm",
                "pnpm",
                "python3",
                "uv",
                "uvx",
                "ripgrep",
                "fd",
                "tmux",
                "openssh-client",
            ]
            .into_iter()
            .map(Into::into)
            .collect(),
        },
        SandboxTemplate {
            id: "node-pnpm".into(),
            description: "Node.js 26 LTS + pnpm sandbox based on Debian Trixie Slim.".into(),
            image: image_ref(prefix, "node-pnpm", tag),
            default_workdir: wd.clone(),
            default_cmd: default_cmd(),
            tools: vec!["node", "npm", "npx", "pnpm", "git", "curl", "jq", "ripgrep", "build-essential"]
                .into_iter()
                .map(Into::into)
                .collect(),
        },
        SandboxTemplate {
            id: "python-uv".into(),
            description: "Python 3.15 + uv/uvx sandbox based on Debian Trixie Slim.".into(),
            image: image_ref(prefix, "python-uv", tag),
            default_workdir: wd.clone(),
            default_cmd: default_cmd(),
            tools: vec!["python3", "uv", "uvx", "git", "curl", "jq", "ripgrep", "build-essential"]
                .into_iter()
                .map(Into::into)
                .collect(),
        },
        SandboxTemplate {
            id: "rust-dev".into(),
            description: "Rust stable development sandbox based on Debian Trixie with cargo, rustfmt, clippy, and OpenSSL dev headers.".into(),
            image: image_ref(prefix, "rust-dev", tag),
            default_workdir: wd,
            default_cmd: default_cmd(),
            tools: vec!["rustc", "cargo", "rustfmt", "clippy", "pkg-config", "libssl-dev", "git", "curl", "jq", "ripgrep"]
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
        let reg = TemplateRegistry::load(
            "ghcr.io/example/sandbox-mcp",
            "v1",
            "debian-slim",
            "/workspace",
            None,
        )
        .unwrap();

        let r = reg.resolve(None, None).unwrap();
        assert_eq!(r.image, "ghcr.io/example/sandbox-mcp/debian-slim:v1");
        assert_eq!(r.template_id, "debian-slim");
        assert_eq!(r.default_workdir.as_deref(), Some("/workspace"));

        let r = reg.resolve(Some("debian-dev"), None).unwrap();
        assert_eq!(r.image, "ghcr.io/example/sandbox-mcp/debian-dev:v1");
        assert_eq!(r.template_id, "debian-dev");

        let r = reg.resolve(None, Some("alpine:3.20")).unwrap();
        assert_eq!(r.image, "alpine:3.20");
        assert_eq!(r.template_id, "custom");
        assert!(r.default_workdir.is_none());

        assert!(reg.resolve(Some("nonexistent"), None).is_err());
    }
}
