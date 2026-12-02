use anyhow::{Context, Result};
use kit_core::paths::{SymlinkMessage, home, write_atomic};
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};

pub const SKILL_MD: &str = include_str!("../SKILL.md");

#[derive(Debug, Serialize)]
pub struct InstalledSkillReport {
    pub installed_paths: Vec<String>,
}

/// Install `herdr-share/SKILL.md` into standard harness skill directories (or an explicit target dir).
pub fn install_skill(explicit_dir: Option<&Path>) -> Result<InstalledSkillReport> {
    let mut targets: Vec<PathBuf> = Vec::new();
    if let Some(dir) = explicit_dir {
        targets.push(dir.to_path_buf());
    } else {
        let h = home()?;
        // Standard skill discovery locations across common agent harnesses
        let candidates = [
            h.join(".agents/skills/herdr-share"),
            h.join(".claude/skills/herdr-share"),
            h.join(".codex/skills/herdr-share"),
            h.join(".gemini/antigravity-cli/skills/herdr-share"),
        ];
        for cand in candidates {
            if let Some(parent) = cand.parent() {
                if parent.exists() || cand.ends_with(".agents/skills/herdr-share") {
                    targets.push(cand);
                }
            }
        }
    }

    let mut installed_paths = Vec::new();
    for dir in targets {
        fs::create_dir_all(&dir)
            .with_context(|| format!("create skill dir {}", dir.display()))?;
        let dest = dir.join("SKILL.md");
        write_atomic(&dest, SKILL_MD.as_bytes(), SymlinkMessage::WithPath)?;
        installed_paths.push(dest.to_string_lossy().to_string());
    }

    Ok(InstalledSkillReport { installed_paths })
}
