use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail};
use tokio::io::AsyncWriteExt;
use tower_lsp::{
    Client,
    lsp_types::{ShowDocumentParams, Uri},
};

const MAX_RESULT_DOCUMENTS: usize = 20;
static RESULT_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub(crate) async fn open_result_document(client: &Client, markdown: &str) -> Result<PathBuf> {
    let directory = std::env::temp_dir().join("sqlx-lsp-results");
    tokio::fs::create_dir_all(&directory)
        .await
        .with_context(|| {
            format!(
                "could not create result directory at {}",
                directory.display()
            )
        })?;
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let sequence = RESULT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let process = std::process::id();
    let path = directory.join(format!("result-{timestamp}-{process}-{sequence}.md"));
    write_result_file(&path, markdown)
        .await
        .with_context(|| format!("could not write query result to {}", path.display()))?;
    prune_result_documents(&directory, &path, MAX_RESULT_DOCUMENTS).await;
    let url = url::Url::from_file_path(&path).map_err(|()| {
        anyhow!(
            "could not convert result path {} to a file URI",
            path.display()
        )
    })?;
    let uri: Uri = url.as_str().parse().context("could not build result URI")?;
    let shown = client
        .show_document(ShowDocumentParams {
            uri,
            external: Some(false),
            take_focus: Some(true),
            selection: None,
        })
        .await
        .context("the editor could not open the result document")?;
    if !shown {
        bail!("the editor declined to open the result document");
    }
    Ok(path)
}

async fn write_result_file(path: &Path, contents: &str) -> std::io::Result<()> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        options.mode(0o600);
    }

    let mut file = options.open(path).await?;
    file.write_all(contents.as_bytes()).await
}

async fn prune_result_documents(directory: &Path, current: &Path, limit: usize) {
    let Ok(mut entries) = tokio::fs::read_dir(directory).await else {
        return;
    };
    let mut documents = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with("result-") || !name.ends_with(".md") {
            continue;
        }
        let Ok(metadata) = entry.metadata().await else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
        documents.push((modified, entry.path()));
    }

    let remove_count = documents.len().saturating_sub(limit.max(1));
    documents.sort_unstable_by(|(left_time, left_path), (right_time, right_path)| {
        left_time
            .cmp(right_time)
            .then_with(|| left_path.cmp(right_path))
    });
    let mut removed = 0;
    for (_, path) in documents {
        if removed == remove_count {
            break;
        }
        if path != current && tokio::fs::remove_file(path).await.is_ok() {
            removed += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn result_documents_are_private_and_bounded() {
        let sequence = RESULT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let directory = std::env::temp_dir().join(format!(
            "sqlx-lsp-result-test-{}-{sequence}",
            std::process::id()
        ));
        tokio::fs::create_dir(&directory).await.unwrap();

        let mut current = PathBuf::new();
        for index in 0..4 {
            current = directory.join(format!("result-{index}.md"));
            write_result_file(&current, "sensitive result")
                .await
                .unwrap();
        }
        prune_result_documents(&directory, &current, 2).await;

        let mut entries = tokio::fs::read_dir(&directory).await.unwrap();
        let mut retained = Vec::new();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            retained.push(entry.path());
        }
        assert_eq!(retained.len(), 2);
        assert!(retained.contains(&current));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = tokio::fs::metadata(&current)
                .await
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        tokio::fs::remove_dir_all(directory).await.unwrap();
    }
}
