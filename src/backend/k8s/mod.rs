//! Reserved Kubernetes backend module (`pods/exec` & lifecycle via `kube-rs`).
//!
//! Intentionally keeps no `kube` dependency yet so the Docker backend stays lightweight
//! and fast to compile until Kubernetes support is implemented.

use anyhow::{Result, anyhow};

#[expect(dead_code, reason = "reserved for future Kubernetes backend")]
pub fn unimplemented_error() -> Result<()> {
    Err(anyhow!(
        "Kubernetes backend is reserved and not implemented yet; use `backend = \"docker\"`"
    ))
}
