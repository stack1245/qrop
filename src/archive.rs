use std::fs::{self, File};
use std::path::{Path, PathBuf};

// Phase 2에서 폴더 zip 스트리밍 구현을 이 모듈에 추가합니다.

#[derive(Debug, Clone)]
pub struct FileMeta {
    pub path: PathBuf,
    pub file_name: String,
    pub size: u64,
    pub mime_type: String,
}

pub fn inspect_single_file(path: &Path) -> Result<FileMeta, String> {
    let metadata = fs::metadata(path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            format!("파일을 찾을 수 없습니다: '{}'", path.display())
        } else {
            format!("파일에 접근할 수 없습니다 '{}': {err}", path.display())
        }
    })?;

    if metadata.is_dir() {
        return Err(format!(
            "'{}'은(는) 폴더입니다. Phase 1에서는 단일 파일 공유만 지원하며, 폴더 zip 스트리밍은 Phase 2에서 지원할 예정입니다.",
            path.display()
        ));
    }

    if !metadata.is_file() {
        return Err(format!(
            "'{}'은(는) 일반 파일이 아닙니다. 공유할 일반 파일을 지정해 주세요.",
            path.display()
        ));
    }

    // 서버·터널 기동 전에 읽기 권한을 즉시 확인합니다.
    File::open(path)
        .map_err(|err| format!("파일 읽기 권한을 확인할 수 없습니다 '{}': {err}", path.display()))?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| "download".to_string());

    let mime_type = mime_guess::from_path(path)
        .first_or_octet_stream()
        .essence_str()
        .to_string();

    Ok(FileMeta {
        path: path.to_path_buf(),
        file_name,
        size: metadata.len(),
        mime_type,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn inspects_valid_single_file() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("한글 보고서.pdf");
        let mut f = File::create(&file_path).unwrap();
        f.write_all(b"hello world").unwrap();

        let meta = inspect_single_file(&file_path).unwrap();
        assert_eq!(meta.file_name, "한글 보고서.pdf");
        assert_eq!(meta.size, 11);
        assert_eq!(meta.mime_type, "application/pdf");
    }

    #[test]
    fn rejects_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist.txt");
        let err = inspect_single_file(&missing).unwrap_err();
        assert!(err.contains("찾을 수 없습니다"));
    }

    #[test]
    fn rejects_directory_with_phase2_notice() {
        let dir = tempfile::tempdir().unwrap();
        let err = inspect_single_file(dir.path()).unwrap_err();
        assert!(err.contains("폴더"));
        assert!(err.contains("Phase 2"));
    }
}
