//! Мелкие файловые помощники.

use std::path::{Path, PathBuf};
use std::time::Duration;

/// Пишет файл через временный и переименование, чтобы при сбое не остался
/// наполовину записанный `server.json` или `config.json`.
pub async fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let tmp = tmp_path(path);
    let result = async {
        tokio::fs::write(&tmp, data).await?;
        rename_with_retry(&tmp, path).await
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    result
}

fn tmp_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    // Имя своё у каждой записи: две одновременные записи одного файла не портят друг другу временный.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    name.push(format!(".{}.tmp", SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    path.with_file_name(name)
}

/// Файл занят другой программой. Windows отвечает «Отказано в доступе», если занят
/// файл назначения, и «Нарушение общего доступа» (32, 33), если занят исходный.
fn is_locked(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::PermissionDenied || (cfg!(windows) && matches!(e.raw_os_error(), Some(32 | 33)))
}

/// На Windows антивирус или индексатор иногда держат только что созданный
/// файл, и переименование не удаётся. Пробуем несколько раз.
pub async fn rename_with_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut attempt = 0;
    loop {
        match tokio::fs::rename(from, to).await {
            Ok(()) => return Ok(()),
            Err(e) if attempt < 10 && is_locked(&e) => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Синхронный вариант для кода внутри `spawn_blocking`.
pub fn rename_with_retry_sync(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut attempt = 0;
    loop {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if attempt < 10 && is_locked(&e) => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(300));
            }
            Err(e) => return Err(e),
        }
    }
}
