use anyhow::{Context, bail};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileChecksum {
    pub path: String,
    pub sha256: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupManifest {
    pub format_version: u32,
    pub created_at: String,
    pub schema_version: i64,
    pub database: FileChecksum,
    pub media_files: Vec<FileChecksum>,
}

#[derive(Debug, Clone)]
pub struct RestoreReport {
    pub schema_version: i64,
    pub database_bytes: u64,
    pub media_files_restored: usize,
}

pub fn sha256_file(path: &Path) -> anyhow::Result<(String, u64)> {
    let mut file = fs::File::open(path)
        .with_context(|| format!("Failed opening {} for hashing", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((hex::encode(hasher.finalize()), total))
}

fn is_safe_filename(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains("..")
        && !name.contains('/')
        && !name.contains('\\')
}

fn copy_atomic(src: &Path, dst: &Path) -> anyhow::Result<()> {
    let parent = dst
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Destination has no parent: {}", dst.display()))?;
    fs::create_dir_all(parent)?;
    let tmp_name = format!(
        ".{}.tmp-{}",
        dst.file_name().and_then(|s| s.to_str()).unwrap_or("file"),
        std::process::id()
    );
    let tmp_path = parent.join(tmp_name);
    fs::copy(src, &tmp_path)
        .with_context(|| format!("Failed copying {} to {}", src.display(), tmp_path.display()))?;
    fs::rename(&tmp_path, dst).with_context(|| {
        format!(
            "Failed moving {} into {}",
            tmp_path.display(),
            dst.display()
        )
    })?;
    Ok(())
}

async fn open_snapshot_readonly(db_path: &Path) -> anyhow::Result<SqlitePool> {
    let opts = SqliteConnectOptions::new()
        .filename(db_path)
        .create_if_missing(false)
        .read_only(true)
        .busy_timeout(Duration::from_millis(5000));
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .with_context(|| format!("Failed opening SQLite file {}", db_path.display()))
}

/// Online consistent backup of SQLite (`VACUUM INTO`) + media assets verified against the
/// snapshot's `media_assets` table + SHA-256 manifest.
///
/// Builds the entire backup inside a sibling staging directory and atomically renames it into
/// `out_dir` only after every check succeeds. If anything fails, only the temporary staging
/// directory is removed — pre-existing files or directories are never touched.
///
/// Fails if:
/// - `out_dir` already exists and is non-empty (or is not a directory);
/// - the snapshot lacks `_sqlx_migrations` (uninitialized/wrong database);
/// - any `media_assets` row in the snapshot is missing from `media_dir` or fails SHA-256 check.
///
/// A valid empty site with 0 `media_assets` rows succeeds cleanly with `media_files: []`.
pub async fn backup_site(
    pool: &SqlitePool,
    media_dir: &Path,
    out_dir: &Path,
) -> anyhow::Result<BackupManifest> {
    let mut out_dir_existed_empty = false;
    if out_dir.exists() {
        if !out_dir.is_dir() {
            bail!(
                "Backup target {} exists and is not a directory",
                out_dir.display()
            );
        }
        let mut entries = fs::read_dir(out_dir)
            .with_context(|| format!("Failed inspecting backup directory {}", out_dir.display()))?;
        if entries.next().is_some() {
            bail!(
                "Backup target {} already exists and is not empty; choose a fresh directory",
                out_dir.display()
            );
        }
        out_dir_existed_empty = true;
    }

    let parent = out_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).with_context(|| {
        format!(
            "Failed creating parent directory for backup {}",
            parent.display()
        )
    })?;
    let abs_parent = fs::canonicalize(parent)?;
    let dir_name = out_dir
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Invalid backup target path: {}", out_dir.display()))?;
    let abs_out = abs_parent.join(dir_name);
    let staging_dir = abs_parent.join(format!(
        ".{dir_name}.backup-tmp-{}",
        uuid::Uuid::new_v4().simple()
    ));
    fs::create_dir_all(&staging_dir).with_context(|| {
        format!(
            "Failed creating backup staging directory {}",
            staging_dir.display()
        )
    })?;

    let abs_db_dest = staging_dir.join("site.db");
    let media_dest_dir = staging_dir.join("media");

    let res: anyhow::Result<BackupManifest> = async {
        let abs_db_str = abs_db_dest
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("Non-UTF-8 backup path: {}", abs_db_dest.display()))?;

        sqlx::query("VACUUM INTO ?")
            .bind(abs_db_str)
            .execute(pool)
            .await
            .with_context(|| format!("SQLite VACUUM INTO failed for {}", abs_db_dest.display()))?;

        // Inspect schema_version and media_assets strictly from the captured snapshot
        let snap_pool = open_snapshot_readonly(&abs_db_dest).await?;

        let schema_version_opt: Option<i64> =
            sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
                .fetch_one(&snap_pool)
                .await
                .context("Snapshot database is missing _sqlx_migrations table")?;
        let Some(schema_version) = schema_version_opt.filter(|&v| v > 0) else {
            snap_pool.close().await;
            bail!("Snapshot database has no applied migrations");
        };

        let expected_media: Vec<(String, String)> = sqlx::query_as(
            "SELECT DISTINCT storage_path, sha256 FROM media_assets ORDER BY storage_path ASC",
        )
        .fetch_all(&snap_pool)
        .await
        .context("Failed reading media_assets from snapshot")?;

        snap_pool.close().await;

        let (db_sha256, db_bytes) = sha256_file(&abs_db_dest)?;
        fs::create_dir_all(&media_dest_dir)?;

        let mut media_files = Vec::with_capacity(expected_media.len());
        for (storage_path, expected_sha256) in expected_media {
            if !is_safe_filename(&storage_path) {
                bail!("Unsafe storage_path in media_assets: {storage_path}");
            }
            let src = media_dir.join(&storage_path);
            if !src.is_file() {
                bail!(
                    "Media file referenced by DB snapshot is missing on disk: {}",
                    src.display()
                );
            }
            let dst = media_dest_dir.join(&storage_path);
            fs::copy(&src, &dst)
                .with_context(|| format!("Failed copying media file {}", src.display()))?;
            let (actual_sha256, bytes) = sha256_file(&dst)?;
            if actual_sha256 != expected_sha256 {
                bail!(
                    "Media SHA-256 mismatch for {}: DB expects {}, disk has {}",
                    storage_path,
                    expected_sha256,
                    actual_sha256
                );
            }
            media_files.push(FileChecksum {
                path: storage_path,
                sha256: actual_sha256,
                bytes,
            });
        }

        let manifest = BackupManifest {
            format_version: 1,
            created_at: Utc::now().to_rfc3339(),
            schema_version,
            database: FileChecksum {
                path: "site.db".to_string(),
                sha256: db_sha256,
                bytes: db_bytes,
            },
            media_files,
        };

        let manifest_json = serde_json::to_string_pretty(&manifest)?;
        let manifest_tmp = staging_dir.join(".manifest.json.tmp");
        let manifest_dst = staging_dir.join("manifest.json");
        fs::write(&manifest_tmp, manifest_json)?;
        fs::rename(&manifest_tmp, &manifest_dst)?;

        if out_dir_existed_empty {
            // Only removes if still empty; refuses if anything appeared concurrently
            fs::remove_dir(&abs_out).with_context(|| {
                format!(
                    "Backup target {} is no longer empty; aborting publish",
                    abs_out.display()
                )
            })?;
        }
        fs::rename(&staging_dir, &abs_out).with_context(|| {
            format!(
                "Failed publishing backup from {} to {}",
                staging_dir.display(),
                abs_out.display()
            )
        })?;

        Ok(manifest)
    }
    .await;

    if res.is_err() {
        // Only remove our own temporary staging directory; never touch pre-existing paths
        let _ = fs::remove_dir_all(&staging_dir);
    }

    res
}

fn ensure_clean_restore_target(
    target_db_path: &Path,
    target_media_dir: &Path,
) -> anyhow::Result<()> {
    if target_db_path.exists() {
        bail!(
            "Restore target database already exists ({}); restore requires a clean empty volume",
            target_db_path.display()
        );
    }
    for suffix in ["-wal", "-shm"] {
        let sidecar = PathBuf::from(format!("{}{}", target_db_path.display(), suffix));
        if sidecar.exists() {
            bail!(
                "Restore target has leftover SQLite sidecar ({}); restore requires a clean empty volume",
                sidecar.display()
            );
        }
    }
    if target_media_dir.exists() {
        if !target_media_dir.is_dir() {
            bail!(
                "Restore target media path exists and is not a directory: {}",
                target_media_dir.display()
            );
        }
        let mut entries = fs::read_dir(target_media_dir).with_context(|| {
            format!(
                "Failed inspecting restore media directory {}",
                target_media_dir.display()
            )
        })?;
        if entries.next().is_some() {
            bail!(
                "Restore target media directory is not empty ({}); restore requires a clean empty volume",
                target_media_dir.display()
            );
        }
    }
    Ok(())
}

/// Verifies all SHA-256 checksums in `from_dir/manifest.json`, stages and verifies the restored
/// SQLite database (`PRAGMA quick_check` + full `media_assets` cross-check) inside a temporary
/// directory, and only then installs media and database into the clean target volume.
///
/// If any verification or copy step fails, the staging directory and any newly written target
/// files are cleaned up so the target volume remains clean for a retry.
pub async fn restore_site(
    from_dir: &Path,
    target_db_path: &Path,
    target_media_dir: &Path,
) -> anyhow::Result<RestoreReport> {
    // 1. Require a completely clean target volume (no existing DB, sidecars, or media files)
    ensure_clean_restore_target(target_db_path, target_media_dir)?;

    // 2. Verify manifest and all source checksums before touching target
    let manifest_path = from_dir.join("manifest.json");
    let manifest_raw = fs::read_to_string(&manifest_path)
        .with_context(|| format!("Failed reading backup manifest {}", manifest_path.display()))?;
    let manifest: BackupManifest = serde_json::from_str(&manifest_raw)
        .with_context(|| format!("Invalid backup manifest {}", manifest_path.display()))?;

    if manifest.format_version != 1 {
        bail!(
            "Unsupported backup format version {}",
            manifest.format_version
        );
    }

    let src_db = from_dir.join(&manifest.database.path);
    if !src_db.is_file() {
        bail!("Backup database file missing: {}", src_db.display());
    }
    let (actual_db_sha, actual_db_bytes) = sha256_file(&src_db)?;
    if actual_db_sha != manifest.database.sha256 || actual_db_bytes != manifest.database.bytes {
        bail!(
            "Backup database checksum mismatch: expected {} ({} bytes), got {} ({} bytes)",
            manifest.database.sha256,
            manifest.database.bytes,
            actual_db_sha,
            actual_db_bytes
        );
    }

    let src_media_dir = from_dir.join("media");
    for entry in &manifest.media_files {
        if !is_safe_filename(&entry.path) {
            bail!("Unsafe media filename in backup manifest: {}", entry.path);
        }
        let src_file = src_media_dir.join(&entry.path);
        if !src_file.is_file() {
            bail!("Backup media file missing: {}", src_file.display());
        }
        let (actual_sha, actual_bytes) = sha256_file(&src_file)?;
        if actual_sha != entry.sha256 || actual_bytes != entry.bytes {
            bail!(
                "Backup media checksum mismatch for {}: expected {}, got {}",
                entry.path,
                entry.sha256,
                actual_sha
            );
        }
    }

    // 3. Stage DB + media in a temporary sibling directory and run full SQLite + media verification
    // BEFORE modifying target_db_path or target_media_dir.
    let db_parent = target_db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(db_parent).with_context(|| {
        format!(
            "Failed creating database parent directory {}",
            db_parent.display()
        )
    })?;

    let staging_root = db_parent.join(format!(
        ".restore-staging-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let staging_db = staging_root.join("site.db");
    let staging_media = staging_root.join("media");

    let stage_and_install: anyhow::Result<RestoreReport> = async {
        fs::create_dir_all(&staging_media).with_context(|| {
            format!(
                "Failed creating restore staging directory {}",
                staging_media.display()
            )
        })?;

        fs::copy(&src_db, &staging_db).with_context(|| {
            format!(
                "Failed staging database {} to {}",
                src_db.display(),
                staging_db.display()
            )
        })?;

        for entry in &manifest.media_files {
            let src_file = src_media_dir.join(&entry.path);
            let staged_file = staging_media.join(&entry.path);
            fs::copy(&src_file, &staged_file).with_context(|| {
                format!(
                    "Failed staging media file {} to {}",
                    src_file.display(),
                    staged_file.display()
                )
            })?;
        }

        // Verify PRAGMA quick_check + every media_assets row in staged DB before publishing
        verify_restored_volume(&staging_db, &staging_media).await?;

        // 4. Publish verified media files first; if anything fails, roll back and never touch target DB
        let created_media_dir = !target_media_dir.exists();
        fs::create_dir_all(target_media_dir).with_context(|| {
            format!(
                "Failed creating restore media directory {}",
                target_media_dir.display()
            )
        })?;

        let mut written_media: Vec<PathBuf> = Vec::with_capacity(manifest.media_files.len());
        let media_res: anyhow::Result<()> = (|| {
            for entry in &manifest.media_files {
                let staged_file = staging_media.join(&entry.path);
                let dst_file = target_media_dir.join(&entry.path);
                if fs::rename(&staged_file, &dst_file).is_err() {
                    copy_atomic(&staged_file, &dst_file)?;
                }
                written_media.push(dst_file);
            }
            Ok(())
        })();

        if let Err(err) = media_res {
            for p in &written_media {
                let _ = fs::remove_file(p);
            }
            if created_media_dir {
                let _ = fs::remove_dir(target_media_dir);
            }
            return Err(err);
        }

        // 5. Publish verified SQLite database atomically into target_db_path
        let db_install_res = fs::rename(&staging_db, target_db_path)
            .or_else(|_| copy_atomic(&staging_db, target_db_path));
        if let Err(err) = db_install_res {
            for p in &written_media {
                let _ = fs::remove_file(p);
            }
            if created_media_dir {
                let _ = fs::remove_dir(target_media_dir);
            }
            return Err(err);
        }

        Ok(RestoreReport {
            schema_version: manifest.schema_version,
            database_bytes: manifest.database.bytes,
            media_files_restored: manifest.media_files.len(),
        })
    }
    .await;

    let _ = fs::remove_dir_all(&staging_root);
    stage_and_install
}

/// Verifies restored DB integrity (`PRAGMA quick_check`) and confirms every `media_assets`
/// row in the restored DB exists in `target_media_dir` with matching SHA-256.
pub async fn verify_restored_volume(
    target_db_path: &Path,
    target_media_dir: &Path,
) -> anyhow::Result<()> {
    let pool = open_snapshot_readonly(target_db_path).await?;
    let integrity: String = sqlx::query_scalar("PRAGMA quick_check")
        .fetch_one(&pool)
        .await
        .context("SQLite quick_check failed on restored database")?;
    if integrity != "ok" {
        pool.close().await;
        bail!("SQLite quick_check failed after restore: {integrity}");
    }

    let expected_media: Vec<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT storage_path, sha256 FROM media_assets ORDER BY storage_path ASC",
    )
    .fetch_all(&pool)
    .await
    .context("Failed reading media_assets from restored database")?;
    pool.close().await;

    for (storage_path, expected_sha256) in expected_media {
        if !is_safe_filename(&storage_path) {
            bail!("Unsafe storage_path in restored DB: {storage_path}");
        }
        let path = target_media_dir.join(&storage_path);
        if !path.is_file() {
            bail!(
                "Restored volume is missing media file referenced by DB: {}",
                path.display()
            );
        }
        let (actual_sha256, _) = sha256_file(&path)?;
        if actual_sha256 != expected_sha256 {
            bail!(
                "Restored media SHA-256 mismatch for {}: expected {}, got {}",
                storage_path,
                expected_sha256,
                actual_sha256
            );
        }
    }
    Ok(())
}
