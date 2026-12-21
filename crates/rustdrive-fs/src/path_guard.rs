use std::path::{Component, Path, PathBuf};
use widestring::{U16CStr, U16CString};
use windows::Win32::Foundation::STATUS_ACCESS_DENIED;
use winfsp::FspError;

/// Resolves a WinFsp NT-style path (e.g. `\dir\file.bin`) against a canonical backing root,
/// preventing path traversal (`..`), drive injection (`:`), or prefix escapes.
pub fn resolve_safe_path(root: &Path, nt_path: &U16CStr) -> winfsp::Result<PathBuf> {
    let raw = nt_path.to_string_lossy();
    let trimmed = raw.trim_start_matches(['\\', '/']);

    let mut out = root.to_path_buf();
    if trimmed.is_empty() {
        return Ok(out);
    }

    for part in trimmed.split(['\\', '/']) {
        if part.is_empty() || part == "." {
            continue;
        }
        // Reject parent traversal, drive letters, or NTFS ADS/device escapes
        if part == ".." || part.contains(':') || part.contains('\0') {
            return Err(FspError::NTSTATUS(STATUS_ACCESS_DENIED.0));
        }
        out.push(part);
    }

    // Double-check component-level containment
    if !out.starts_with(root) {
        return Err(FspError::NTSTATUS(STATUS_ACCESS_DENIED.0));
    }
    for comp in out.strip_prefix(root).unwrap_or(Path::new("")).components() {
        if matches!(comp, Component::ParentDir | Component::Prefix(_) | Component::RootDir) {
            return Err(FspError::NTSTATUS(STATUS_ACCESS_DENIED.0));
        }
    }

    Ok(out)
}

pub fn path_to_u16(path: &Path) -> winfsp::Result<U16CString> {
    U16CString::from_os_str(path.as_os_str())
        .map_err(|_| FspError::NTSTATUS(STATUS_ACCESS_DENIED.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use widestring::u16cstr;

    #[test]
    fn test_valid_paths() {
        let root = Path::new(r"C:\Backing");
        assert_eq!(resolve_safe_path(root, u16cstr!(r"\")).unwrap(), PathBuf::from(r"C:\Backing"));
        assert_eq!(
            resolve_safe_path(root, u16cstr!(r"\a\b\test.dat")).unwrap(),
            PathBuf::from(r"C:\Backing\a\b\test.dat")
        );
    }

    #[test]
    fn test_rejects_traversal_and_drive_injection() {
        let root = Path::new(r"C:\Backing");
        assert!(resolve_safe_path(root, u16cstr!(r"\..\Windows\System32")).is_err());
        assert!(resolve_safe_path(root, u16cstr!(r"\foo\..\..\secret")).is_err());
        assert!(resolve_safe_path(root, u16cstr!(r"\C:\Windows")).is_err());
        assert!(resolve_safe_path(root, u16cstr!(r"\file.txt:ads")).is_err());
    }
}
