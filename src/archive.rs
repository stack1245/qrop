use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokio::io::DuplexStream;
use tokio_util::io::{ReaderStream, SyncIoBridge};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

const ZIP_STREAM_BUFFER_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareKind {
    SingleFile {
        size: u64,
    },
    Directory {
        file_count: usize,
        total_uncompressed_bytes: u64,
    },
}

#[derive(Debug, Clone)]
pub struct ShareTarget {
    pub path: PathBuf,
    pub download_name: String,
    pub mime_type: String,
    pub kind: ShareKind,
}

impl ShareTarget {
    pub fn exact_size(&self) -> Option<u64> {
        match self.kind {
            ShareKind::SingleFile { size } => Some(size),
            ShareKind::Directory { .. } => None,
        }
    }

    #[cfg(test)]
    pub fn is_directory(&self) -> bool {
        matches!(self.kind, ShareKind::Directory { .. })
    }
}

#[derive(Debug, Clone)]
struct ArchiveEntry {
    disk_path: PathBuf,
    archive_path: String,
    size: u64,
}

pub fn inspect_share_target(path: &Path) -> Result<ShareTarget, String> {
    let metadata = fs::metadata(path).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            format!("파일 또는 폴더를 찾을 수 없습니다: '{}'", path.display())
        } else {
            format!("경로에 접근할 수 없습니다 '{}': {err}", path.display())
        }
    })?;

    if metadata.is_dir() {
        let entries = collect_directory_entries(path)?;
        if entries.is_empty() {
            return Err(format!(
                "'{}'은(는) 비어 있는 폴더(또는 심볼릭 링크만 포함)입니다. 공유할 파일을 1개 이상 포함해 주세요.",
                path.display()
            ));
        }
        let file_count = entries.len();
        let total_uncompressed_bytes = entries
            .iter()
            .fold(0u64, |acc, entry| acc.saturating_add(entry.size));
        let folder_name = resolve_folder_name(path);
        return Ok(ShareTarget {
            path: path.to_path_buf(),
            download_name: format!("{folder_name}.zip"),
            mime_type: "application/zip".to_string(),
            kind: ShareKind::Directory {
                file_count,
                total_uncompressed_bytes,
            },
        });
    }

    if !metadata.is_file() {
        return Err(format!(
            "'{}'은(는) 일반 파일이나 폴더가 아닙니다. 공유할 대상을 다시 지정해 주세요.",
            path.display()
        ));
    }

    // 서버·터널 기동 전에 읽기 권한을 즉시 확인합니다.
    File::open(path)
        .map_err(|err| format!("파일 읽기 권한을 확인할 수 없습니다 '{}': {err}", path.display()))?;

    let download_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| "download".to_string());

    let mime_type = mime_guess::from_path(path)
        .first_or_octet_stream()
        .essence_str()
        .to_string();

    Ok(ShareTarget {
        path: path.to_path_buf(),
        download_name,
        mime_type,
        kind: ShareKind::SingleFile {
            size: metadata.len(),
        },
    })
}

fn resolve_folder_name(path: &Path) -> String {
    let direct = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty() && *s != "." && *s != "..");
    if let Some(name) = direct {
        return name.to_string();
    }

    fs::canonicalize(path)
        .ok()
        .and_then(|canon| {
            canon
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| "archive".to_string())
}

pub fn normalize_archive_path(rel_path: &Path) -> Result<String, String> {
    let mut parts = Vec::new();
    for component in rel_path.components() {
        match component {
            Component::Normal(segment) => {
                let s = segment
                    .to_str()
                    .ok_or_else(|| format!("UTF-8로 변환할 수 없는 경로입니다: '{}'", rel_path.display()))?;
                if !s.is_empty() {
                    parts.push(s);
                }
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "허용되지 않는 상대 경로입니다: '{}'",
                    rel_path.display()
                ));
            }
        }
    }

    if parts.is_empty() {
        return Err(format!("비어 있는 zip 엔트리 경로입니다: '{}'", rel_path.display()));
    }

    Ok(parts.join("/"))
}

fn collect_directory_entries(root: &Path) -> Result<Vec<ArchiveEntry>, String> {
    let mut entries = Vec::new();
    collect_recursive(root, root, &mut entries)?;
    entries.sort_by(|a, b| a.archive_path.cmp(&b.archive_path));
    Ok(entries)
}

fn collect_recursive(
    root: &Path,
    dir: &Path,
    out: &mut Vec<ArchiveEntry>,
) -> Result<(), String> {
    let read_dir = fs::read_dir(dir)
        .map_err(|err| format!("폴더를 읽을 수 없습니다 '{}': {err}", dir.display()))?;

    for item in read_dir {
        let entry = item
            .map_err(|err| format!("폴더 항목을 읽을 수 없습니다 '{}': {err}", dir.display()))?;
        let file_type = entry
            .file_type()
            .map_err(|err| format!("파일 종류를 확인할 수 없습니다 '{}': {err}", entry.path().display()))?;

        // 심볼릭 링크는 무한 루프 및 외부 경로 유출 방지를 위해 기본 스킵합니다.
        if file_type.is_symlink() {
            continue;
        }

        let entry_path = entry.path();
        if file_type.is_dir() {
            collect_recursive(root, &entry_path, out)?;
        } else if file_type.is_file() {
            let meta = fs::symlink_metadata(&entry_path).map_err(|err| {
                format!("파일 정보를 읽을 수 없습니다 '{}': {err}", entry_path.display())
            })?;
            if meta.file_type().is_symlink() || !meta.is_file() {
                continue;
            }
            File::open(&entry_path).map_err(|err| {
                format!("파일 읽기 권한을 확인할 수 없습니다 '{}': {err}", entry_path.display())
            })?;
            let rel = entry_path.strip_prefix(root).map_err(|_| {
                format!(
                    "상대 경로 계산에 실패했습니다: '{}'",
                    entry_path.display()
                )
            })?;
            let archive_path = normalize_archive_path(rel)?;
            out.push(ArchiveEntry {
                disk_path: entry_path,
                archive_path,
                size: meta.len(),
            });
        }
    }

    Ok(())
}

pub fn spawn_zip_stream(root: PathBuf) -> (ReaderStream<DuplexStream>, Arc<AtomicBool>) {
    let (reader, writer) = tokio::io::duplex(ZIP_STREAM_BUFFER_BYTES);
    let finished_ok = Arc::new(AtomicBool::new(false));
    let finished_flag = Arc::clone(&finished_ok);

    tokio::task::spawn_blocking(move || {
        if let Err(err) = write_zip_stream(&root, writer, &finished_flag) {
            eprintln!("zip 스트리밍 오류 '{}': {err}", root.display());
        }
    });

    (ReaderStream::new(reader), finished_ok)
}

fn write_zip_stream(
    root: &Path,
    writer: DuplexStream,
    finished_ok: &AtomicBool,
) -> Result<(), String> {
    let entries = collect_directory_entries(root)?;
    let mut bridge = SyncIoBridge::new(writer);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    {
        let mut zip = ZipWriter::new_stream(&mut bridge);
        for entry in entries {
            let meta = match fs::symlink_metadata(&entry.disk_path) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if meta.file_type().is_symlink() || !meta.is_file() {
                continue;
            }
            zip.start_file(&entry.archive_path, options).map_err(|err| {
                format!("zip 엔트리 시작 실패 '{}': {err}", entry.archive_path)
            })?;
            let mut file = File::open(&entry.disk_path).map_err(|err| {
                format!("파일 열기 실패 '{}': {err}", entry.disk_path.display())
            })?;
            io::copy(&mut file, &mut zip).map_err(|err| {
                format!("zip 쓰기 실패 '{}': {err}", entry.archive_path)
            })?;
        }
        zip.finish()
            .map_err(|err| format!("zip 마무리 실패: {err}"))?;
    }

    bridge
        .flush()
        .map_err(|err| format!("zip 스트림 플러시 실패: {err}"))?;
    // DuplexStream 드롭(EOF 전송) 전에 완료 플래그를 기록해 리더 레이스 컨디션을 방지합니다.
    finished_ok.store(true, Ordering::Release);
    drop(bridge);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Read};
    use std::pin::Pin;
    use futures_core::Stream;

    #[test]
    fn inspects_valid_single_file() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("한글 보고서.pdf");
        let mut f = File::create(&file_path).unwrap();
        f.write_all(b"hello world").unwrap();

        let target = inspect_share_target(&file_path).unwrap();
        assert_eq!(target.download_name, "한글 보고서.pdf");
        assert_eq!(target.exact_size(), Some(11));
        assert_eq!(target.mime_type, "application/pdf");
        assert!(!target.is_directory());
    }

    #[test]
    fn rejects_missing_path() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist.txt");
        let err = inspect_share_target(&missing).unwrap_err();
        assert!(err.contains("찾을 수 없습니다"));
    }

    #[test]
    fn rejects_empty_directory() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("빈폴더");
        fs::create_dir(&empty).unwrap();
        let err = inspect_share_target(&empty).unwrap_err();
        assert!(err.contains("비어 있는 폴더"));

        let only_subdir = dir.path().join("하위만");
        fs::create_dir_all(only_subdir.join("sub")).unwrap();
        let err2 = inspect_share_target(&only_subdir).unwrap_err();
        assert!(err2.contains("비어 있는 폴더"));
    }

    #[test]
    fn normalizes_and_rejects_traversal_paths() {
        assert_eq!(
            normalize_archive_path(Path::new("문서/한글 보고서.txt")).unwrap(),
            "문서/한글 보고서.txt"
        );
        assert_eq!(
            normalize_archive_path(Path::new("./a/b/c.bin")).unwrap(),
            "a/b/c.bin"
        );
        assert!(normalize_archive_path(Path::new("../secret.txt")).is_err());
        assert!(normalize_archive_path(Path::new("a/../b.txt")).is_err());
        assert!(normalize_archive_path(Path::new("/etc/passwd")).is_err());
        assert!(normalize_archive_path(Path::new("")).is_err());
    }

    #[tokio::test]
    async fn streams_nested_korean_directory_as_valid_zip() {
        let root_tmp = tempfile::tempdir().unwrap();
        let share_dir = root_tmp.path().join("공유 폴더");
        fs::create_dir_all(share_dir.join("문서")).unwrap();
        fs::create_dir_all(share_dir.join("data")).unwrap();

        let txt_content = "한글 보고서 내용입니다!\nline 2";
        let bin_content: Vec<u8> = (0..1024).map(|i| (i % 251) as u8).collect();
        fs::write(share_dir.join("문서/한글 보고서.txt"), txt_content.as_bytes()).unwrap();
        fs::write(share_dir.join("data/sample.bin"), &bin_content).unwrap();

        let target = inspect_share_target(&share_dir).unwrap();
        assert!(target.is_directory());
        assert_eq!(target.download_name, "공유 폴더.zip");
        assert_eq!(target.mime_type, "application/zip");
        assert_eq!(target.exact_size(), None);
        assert_eq!(
            target.kind,
            ShareKind::Directory {
                file_count: 2,
                total_uncompressed_bytes: (txt_content.len() + bin_content.len()) as u64,
            }
        );

        let (mut stream, finished_ok) = spawn_zip_stream(share_dir);
        let mut zip_bytes = Vec::new();
        while let Some(chunk) =
            std::future::poll_fn(|cx| Pin::new(&mut stream).poll_next(cx)).await
        {
            zip_bytes.extend_from_slice(&chunk.unwrap());
        }
        assert!(finished_ok.load(Ordering::Acquire));

        let mut archive = zip::ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        let mut names = Vec::new();
        for i in 0..archive.len() {
            names.push(archive.by_index(i).unwrap().name().unwrap().into_owned());
        }
        names.sort();
        assert_eq!(names, vec!["data/sample.bin", "문서/한글 보고서.txt"]);

        let mut got_txt = String::new();
        archive
            .by_name("문서/한글 보고서.txt")
            .unwrap()
            .read_to_string(&mut got_txt)
            .unwrap();
        assert_eq!(got_txt, txt_content);

        let mut got_bin = Vec::new();
        archive
            .by_name("data/sample.bin")
            .unwrap()
            .read_to_end(&mut got_bin)
            .unwrap();
        assert_eq!(got_bin, bin_content);
    }

    #[test]
    fn skips_symlinks_when_collecting_entries() {
        let root_tmp = tempfile::tempdir().unwrap();
        let outside = root_tmp.path().join("outside.txt");
        fs::write(&outside, b"do not leak").unwrap();

        let share_dir = root_tmp.path().join("share");
        fs::create_dir(&share_dir).unwrap();
        fs::write(share_dir.join("real.txt"), b"ok").unwrap();

        let link_path = share_dir.join("leak.txt");
        #[cfg(unix)]
        let symlink_created = std::os::unix::fs::symlink(&outside, &link_path).is_ok();
        #[cfg(windows)]
        let symlink_created = std::os::windows::fs::symlink_file(&outside, &link_path).is_ok();

        if !symlink_created {
            // 비관리자 Windows 환경 등 심볼릭 링크 생성 권한이 없으면 스킵합니다.
            return;
        }

        let entries = collect_directory_entries(&share_dir).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].archive_path, "real.txt");
    }
}
