//! Deletes only the native session inventory, with ownership evidence kept last.
use serde::{Serialize, Deserialize};
use std::path::{Path, PathBuf};
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Inventory { pub folder: PathBuf }
fn regular_directory(path: &Path) -> Result<(), String> {
    // Check every ancestor: canonicalize alone follows junctions/symlinks.
    for ancestor in path.ancestors() {
        let metadata = std::fs::symlink_metadata(ancestor).map_err(|e| e.to_string())?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() { return Err("unsafe_cleanup_directory".into()); }
        #[cfg(windows)] {
            use std::os::windows::fs::MetadataExt;
            if metadata.file_attributes() & 0x400 != 0 { return Err("unsafe_cleanup_reparse_point".into()); }
        }
    }
    Ok(())
}
fn known_file(name: &str, checkpoints: bool) -> bool {
    if checkpoints { return name.strip_prefix("audio_chunk_").and_then(|n| n.strip_suffix(".mp4")).is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit())) || name == "concat_list.txt"; }
    matches!(name, "metadata.json" | "transcripts.json" | "transcript.txt" | "audio.mp4" | ".metadata.json.tmp" | ".transcripts.json.tmp")
}
impl Inventory {
    pub fn capture(folder: PathBuf, session: &str) -> Result<Self, String> {
        let inventory = Self { folder };
        inventory.validate(session)?;
        Ok(inventory)
    }
    fn validate(&self, session: &str) -> Result<(), String> {
        if !self.folder.is_absolute() { return Err("unsafe_cleanup_directory".into()); }
        regular_directory(&self.folder)?;
        let path = self.folder.join("metadata.json");
        let metadata = std::fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        if !metadata.is_file() || metadata.file_type().is_symlink() { return Err("unsafe_cleanup_metadata".into()); }
        let metadata: serde_json::Value = serde_json::from_slice(&std::fs::read(path).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        if metadata["session_key"].as_str() != Some(session) { return Err("cleanup_ownership_mismatch".into()); }
        Ok(())
    }
    fn entries(&self, folder: &Path, checkpoints: bool) -> Result<Vec<PathBuf>, String> {
        let mut files = vec![];
        for entry in std::fs::read_dir(folder).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();
            let metadata = std::fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
            if metadata.file_type().is_symlink() { return Err("unsafe_cleanup_symlink".into()); }
            #[cfg(windows)] {
                use std::os::windows::fs::MetadataExt;
                if metadata.file_attributes() & 0x400 != 0 { return Err("unsafe_cleanup_reparse_point".into()); }
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !checkpoints && name == ".checkpoints" && metadata.is_dir() {
                self.entries(&path, true)?;
            } else if !metadata.is_file() || !known_file(&name, checkpoints) { return Err("unknown_cleanup_artifact".into()); }
            files.push(path);
        }
        Ok(files)
    }
    pub fn remove_payload(&self, session: &str) -> Result<(), String> {
        self.validate(session)?;
        for path in self.entries(&self.folder, false)? {
            if path.file_name().is_some_and(|n| n == "metadata.json") { continue; }
            if path.is_dir() {
                for file in self.entries(&path, true)? { std::fs::remove_file(file).map_err(|e| e.to_string())?; }
                std::fs::remove_dir(path).map_err(|e| e.to_string())?;
            } else { std::fs::remove_file(path).map_err(|e| e.to_string())?; }
        }
        Ok(())
    }
    pub fn remove_recovery(&self, session: &str) -> Result<(), String> {
        // Payload proof is durable before metadata deletion. Missing metadata on
        // retry means the final unlink committed before its SQLite proof.
        match std::fs::symlink_metadata(&self.folder) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.to_string()), _ => {}
        }
        regular_directory(&self.folder)?;
        if self.folder.join("metadata.json").exists() {
            self.validate(session)?;
            if std::fs::read_dir(&self.folder).map_err(|e| e.to_string())?.count() != 1 { return Err("cleanup_payload_remaining".into()); }
            std::fs::remove_file(self.folder.join("metadata.json")).map_err(|e| e.to_string())?;
        }
        std::fs::remove_dir(&self.folder).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture(root: &Path, key: &str) -> Inventory {
        std::fs::create_dir_all(root.join(".checkpoints")).unwrap();
        std::fs::write(root.join("metadata.json"), serde_json::to_vec(&serde_json::json!({"session_key":key})).unwrap()).unwrap();
        std::fs::write(root.join("transcripts.json"), b"synthetic").unwrap();
        std::fs::write(root.join(".checkpoints/audio_chunk_000.mp4"), b"synthetic").unwrap();
        Inventory::capture(root.into(), key).unwrap()
    }
    #[test]
    fn discard_inventory_preserves_ownership_until_last_unlink_and_retries_missing_files() {
        let root = tempfile::tempdir().unwrap();
        let inventory = fixture(&root.path().join("cancelled"), "cancelled");
        let neighbor = fixture(&root.path().join("neighbor"), "neighbor");
        inventory.remove_payload("cancelled").unwrap();
        assert!(inventory.folder.join("metadata.json").exists());
        assert!(!inventory.folder.join("transcripts.json").exists());
        inventory.remove_payload("cancelled").unwrap();
        inventory.remove_recovery("cancelled").unwrap();
        inventory.remove_recovery("cancelled").unwrap();
        assert!(neighbor.folder.join("transcripts.json").exists());
    }
    #[test]
    fn discard_inventory_rejects_wrong_metadata_and_unknown_artifacts_without_deletion() {
        let root = tempfile::tempdir().unwrap();
        let inventory = fixture(&root.path().join("cancelled"), "cancelled");
        assert!(inventory.remove_payload("foreign").is_err());
        std::fs::write(inventory.folder.join("foreign.txt"), b"neighbor").unwrap();
        assert!(inventory.remove_payload("cancelled").is_err());
        assert!(inventory.folder.join("transcripts.json").exists());
    }
    #[test]
    fn discard_live_inventory_does_not_scan_moving_payload_but_cleanup_rechecks_it() {
        let root = tempfile::tempdir().unwrap();
        let inventory = fixture(&root.path().join("cancelled"), "cancelled");
        // A transient payload shape is not ownership evidence during capture.
        let transient = inventory.folder.join(".transcripts.json.tmp");
        std::fs::create_dir(&transient).unwrap();
        let captured = Inventory::capture(inventory.folder.clone(), "cancelled").unwrap();
        assert!(captured.remove_payload("cancelled").is_err());
        assert!(captured.folder.join("transcripts.json").exists());
        std::fs::remove_dir(transient).unwrap();
        captured.remove_payload("cancelled").unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn discard_inventory_never_follows_foreign_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let inventory = fixture(&root.path().join("cancelled"), "cancelled");
        let neighbor = fixture(&root.path().join("neighbor"), "neighbor");
        std::fs::remove_file(inventory.folder.join("transcripts.json")).unwrap();
        std::os::unix::fs::symlink(neighbor.folder.join("transcripts.json"), inventory.folder.join("transcripts.json")).unwrap();
        assert!(inventory.remove_payload("cancelled").is_err());
        assert!(neighbor.folder.join("transcripts.json").exists());
    }
    #[cfg(windows)]
    #[test]
    fn discard_inventory_never_follows_foreign_junctions() {
        let root = tempfile::tempdir().unwrap();
        let inventory = fixture(&root.path().join("cancelled"), "cancelled");
        let neighbor = fixture(&root.path().join("neighbor"), "neighbor");
        std::fs::remove_file(inventory.folder.join(".checkpoints/audio_chunk_000.mp4")).unwrap();
        std::fs::remove_dir(inventory.folder.join(".checkpoints")).unwrap();
        let status = std::process::Command::new("cmd").args(["/C", "mklink", "/J"])
            .arg(inventory.folder.join(".checkpoints")).arg(neighbor.folder.join(".checkpoints")).status().unwrap();
        assert!(status.success());
        assert!(inventory.remove_payload("cancelled").is_err());
        assert!(neighbor.folder.join(".checkpoints/audio_chunk_000.mp4").exists());
        std::fs::remove_dir(inventory.folder.join(".checkpoints")).unwrap();
    }
}
