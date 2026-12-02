use crate::model::{
    ArtifactInline, ArtifactMeta, BundleRecord, ClientConfig, DraftArtifact, DraftBundle,
    now_ms, sha256_hex,
};
use anyhow::{Context, Result, bail, ensure};
use kit_core::paths::{SymlinkMessage, write_atomic};
use std::fs;
use std::path::{Path, PathBuf};

/// Validate a safe single-component identifier (bundle id, draft id, artifact id, sha256).
pub fn safe_id(id: &str) -> Result<&str> {
    ensure!(
        !id.is_empty()
            && id.len() <= 96
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')),
        "invalid identifier: {id}"
    );
    ensure!(!id.contains(".."), "invalid identifier: {id}");
    Ok(id)
}

/// Sanitize a filename to a safe basename.
pub fn safe_filename(name: &str, fallback: &str) -> String {
    let base = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(fallback);
    let clean: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(96)
        .collect();
    if clean.is_empty() || clean == "." || clean == ".." {
        fallback.to_string()
    } else {
        clean
    }
}

/// Server-side persistent store (bundles JSON + content-addressed blobs).
#[derive(Debug, Clone)]
pub struct ServerStore {
    root: PathBuf,
}

impl ServerStore {
    pub fn open(root: PathBuf) -> Result<Self> {
        fs::create_dir_all(root.join("bundles"))
            .with_context(|| format!("create bundles dir in {}", root.display()))?;
        fs::create_dir_all(root.join("blobs"))
            .with_context(|| format!("create blobs dir in {}", root.display()))?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn put_blob(&self, bytes: &[u8]) -> Result<String> {
        let hash = sha256_hex(bytes);
        let path = self.root.join("blobs").join(&hash);
        if !path.exists() {
            write_atomic(&path, bytes, SymlinkMessage::WithPath)?;
        }
        Ok(hash)
    }

    pub fn get_blob(&self, sha256: &str) -> Result<Vec<u8>> {
        let clean = safe_id(sha256)?;
        let path = self.root.join("blobs").join(clean);
        fs::read(&path).with_context(|| format!("read blob {clean}"))
    }

    pub fn save_bundle(&self, bundle: &BundleRecord) -> Result<()> {
        let id = safe_id(&bundle.id)?;
        let path = self.root.join("bundles").join(format!("{id}.json"));
        let bytes = serde_json::to_vec_pretty(bundle)?;
        write_atomic(&path, &bytes, SymlinkMessage::WithPath)
    }

    pub fn load_bundle(&self, id: &str) -> Result<Option<BundleRecord>> {
        let id = safe_id(id)?;
        let path = self.root.join("bundles").join(format!("{id}.json"));
        if !path.exists() {
            return Ok(None);
        }
        let bytes = fs::read(&path).with_context(|| format!("read bundle {id}"))?;
        let bundle: BundleRecord = serde_json::from_slice(&bytes)?;
        Ok(Some(bundle))
    }

    pub fn load_all_bundles(&self) -> Result<Vec<BundleRecord>> {
        let dir = self.root.join("bundles");
        let mut out = Vec::new();
        if !dir.exists() {
            return Ok(out);
        }
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("json") {
                if let Ok(bytes) = fs::read(&path) {
                    if let Ok(bundle) = serde_json::from_slice::<BundleRecord>(&bytes) {
                        out.push(bundle);
                    }
                }
            }
        }
        out.sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms));
        Ok(out)
    }
}

/// Client-side local state: config, drafts, and materialized bundle cache.
#[derive(Debug, Clone)]
pub struct LocalStore {
    root: PathBuf,
}

impl LocalStore {
    pub fn open(data_root: &Path) -> Result<Self> {
        let root = data_root.join("share");
        fs::create_dir_all(root.join("drafts"))?;
        fs::create_dir_all(root.join("cache"))?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn config_path(&self) -> PathBuf {
        self.root.join("config.json")
    }

    pub fn load_config(&self) -> Result<ClientConfig> {
        let path = self.config_path();
        if !path.exists() {
            return Ok(ClientConfig::default());
        }
        let bytes = fs::read(&path)?;
        let mut cfg: ClientConfig = serde_json::from_slice(&bytes)?;
        // Env overrides always take precedence when explicitly set
        if let Ok(url) = std::env::var("HERDR_SHARE_SERVER") {
            if !url.trim().is_empty() {
                cfg.server_url = url.trim().to_string();
            }
        }
        if let Ok(handle) = std::env::var("HERDR_SHARE_HANDLE") {
            if !handle.trim().is_empty() {
                cfg.handle = crate::model::normalize_handle(&handle);
            }
        }
        if let Ok(token) = std::env::var("HERDR_SHARE_TOKEN") {
            if !token.trim().is_empty() {
                cfg.token = Some(token.trim().to_string());
            }
        }
        Ok(cfg)
    }

    pub fn save_config(&self, cfg: &ClientConfig) -> Result<()> {
        fs::create_dir_all(&self.root)?;
        let bytes = serde_json::to_vec_pretty(cfg)?;
        write_atomic(&self.config_path(), &bytes, SymlinkMessage::WithPath)
    }

    // ---- Draft management ----

    fn draft_dir(&self, draft_id: &str) -> Result<PathBuf> {
        Ok(self.root.join("drafts").join(safe_id(draft_id)?))
    }

    pub fn save_draft(&self, draft: &DraftBundle) -> Result<()> {
        let dir = self.draft_dir(&draft.draft_id)?;
        fs::create_dir_all(dir.join("blobs"))?;
        let bytes = serde_json::to_vec_pretty(draft)?;
        write_atomic(&dir.join("draft.json"), &bytes, SymlinkMessage::WithPath)
    }

    pub fn load_draft(&self, draft_id: &str) -> Result<DraftBundle> {
        let dir = self.draft_dir(draft_id)?;
        let path = dir.join("draft.json");
        if !path.exists() {
            bail!("draft not found: {draft_id}");
        }
        let bytes = fs::read(&path)?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub fn add_draft_blob(&self, draft_id: &str, filename: &str, bytes: &[u8]) -> Result<String> {
        let dir = self.draft_dir(draft_id)?;
        fs::create_dir_all(dir.join("blobs"))?;
        let safe = safe_filename(filename, "artifact.bin");
        let blob_name = format!("{}-{safe}", now_ms());
        let path = dir.join("blobs").join(&blob_name);
        write_atomic(&path, bytes, SymlinkMessage::WithPath)?;
        Ok(blob_name)
    }

    pub fn read_draft_blob(&self, draft_id: &str, artifact: &DraftArtifact) -> Result<Vec<u8>> {
        let dir = self.draft_dir(draft_id)?;
        let blob_name = safe_id(&artifact.blob_file)?;
        fs::read(dir.join("blobs").join(blob_name))
            .with_context(|| format!("read draft blob {}", artifact.blob_file))
    }

    pub fn list_drafts(&self) -> Result<Vec<DraftBundle>> {
        let dir = self.root.join("drafts");
        let mut out = Vec::new();
        if !dir.exists() {
            return Ok(out);
        }
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path().join("draft.json");
            if path.is_file() {
                if let Ok(bytes) = fs::read(&path) {
                    if let Ok(draft) = serde_json::from_slice::<DraftBundle>(&bytes) {
                        out.push(draft);
                    }
                }
            }
        }
        out.sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms));
        Ok(out)
    }

    pub fn delete_draft(&self, draft_id: &str) -> Result<()> {
        let dir = self.draft_dir(draft_id)?;
        if dir.exists() {
            fs::remove_dir_all(&dir)?;
        }
        Ok(())
    }

    // ---- Materialized bundle cache (for local Herdr mod viewing & browser preview) ----

    pub fn materialize_bundle(
        &self,
        bundle_id: &str,
        rev: u32,
        artifacts: &mut [ArtifactInline],
    ) -> Result<PathBuf> {
        let bid = safe_id(bundle_id)?;
        let rev_dir = self
            .root
            .join("cache")
            .join(bid)
            .join(format!("rev-{rev}"));
        fs::create_dir_all(&rev_dir)?;

        for art in artifacts.iter_mut() {
            let filename = safe_filename(&art.meta.name, &format!("{}.bin", art.meta.id));
            let file_path = rev_dir.join(format!("{}-{filename}", art.meta.id));
            if let Some(b64) = &art.content_base64 {
                if let Ok(bytes) = crate::model::decode_base64(b64) {
                    write_atomic(&file_path, &bytes, SymlinkMessage::WithPath)?;
                    art.local_path = Some(file_path.to_string_lossy().to_string());
                }
            } else if let Some(text) = &art.text {
                write_atomic(&file_path, text.as_bytes(), SymlinkMessage::WithPath)?;
                art.local_path = Some(file_path.to_string_lossy().to_string());
            }
        }
        Ok(rev_dir)
    }

    pub fn cached_artifact_path(&self, bundle_id: &str, rev: u32, meta: &ArtifactMeta) -> Result<PathBuf> {
        let bid = safe_id(bundle_id)?;
        let filename = safe_filename(&meta.name, &format!("{}.bin", meta.id));
        Ok(self
            .root
            .join("cache")
            .join(bid)
            .join(format!("rev-{rev}"))
            .join(format!("{}-{filename}", meta.id)))
    }
}
