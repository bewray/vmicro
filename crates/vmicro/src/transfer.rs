#[cfg(unix)]
use micro_rpc::{MAX_TRANSFER_BLOB_BYTES, SerialRpcClient, TransferEntry};
#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::io::Write;
use std::path::{Component, Path};
#[cfg(unix)]
use std::time::Duration;

pub fn validate_path(path: &Path) -> Result<(), String> {
    if path.is_absolute() {
        return Err("absolute transfer path is forbidden".into());
    }
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                let text = part.to_str().ok_or("transfer path must be UTF-8")?;
                if text == ".." {
                    return Err("parent path component is forbidden".into());
                }
                if text.starts_with('.') {
                    return Err("hidden paths are forbidden".into());
                }
                parts.push(text);
            }
            _ => return Err("invalid transfer path component".into()),
        }
    }
    if parts.windows(2).any(|p| p[0] == ".git" && p[1] == "hooks") {
        return Err(".git/hooks is forbidden".into());
    }
    Ok(())
}

#[cfg(unix)]
pub fn collect(src: &Path) -> Result<Vec<TransferEntry>, String> {
    let root = fs::canonicalize(src).map_err(|e| format!("source directory: {e}"))?;
    if !root.is_dir() {
        return Err("--src must be a directory".into());
    }
    let mut files = Vec::new();
    visit(&root, &root, &mut files)?;
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}
#[cfg(unix)]
fn visit(root: &Path, dir: &Path, out: &mut Vec<TransferEntry>) -> Result<(), String> {
    let mut children = fs::read_dir(dir)
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    children.sort_by_key(|e| e.file_name());
    for child in children {
        let path = child.path();
        let rel = path.strip_prefix(root).map_err(|e| e.to_string())?;
        validate_path(rel)?;
        let meta = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        if meta.file_type().is_symlink() {
            return Err(format!("symlink refused: {}", rel.display()));
        }
        if meta.is_dir() {
            visit(root, &path, out)?;
        } else if meta.is_file() {
            let data = fs::read(&path).map_err(|e| e.to_string())?;
            if data.len() > MAX_TRANSFER_BLOB_BYTES {
                return Err(format!("file exceeds 6 MiB: {}", rel.display()));
            }
            out.push(TransferEntry {
                path: rel
                    .to_str()
                    .ok_or("transfer path must be UTF-8")?
                    .as_bytes()
                    .to_vec(),
                mode: if is_executable(&meta) { 0o755 } else { 0o644 },
                data,
            });
        } else {
            return Err(format!("unsupported source entry: {}", rel.display()));
        }
    }
    Ok(())
}
#[cfg(unix)]
fn is_executable(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}
#[cfg(unix)]
pub fn copy_in(
    client: &SerialRpcClient<micro_rpc::UnixSocketDialer>,
    src: &Path,
) -> Result<(), String> {
    let entries = collect(src)?;
    client
        .copy_in(&entries, Duration::from_secs(300))
        .map_err(|e| e.to_string())
}
#[cfg(unix)]
pub fn export(
    client: &SerialRpcClient<micro_rpc::UnixSocketDialer>,
    out: &Path,
) -> Result<(), String> {
    let entries = client
        .export_diff(Duration::from_secs(300))
        .map_err(|e| e.to_string())?;
    let mut file = fs::File::create(out).map_err(|e| e.to_string())?;
    for entry in entries {
        validate_path(Path::new(
            std::str::from_utf8(&entry.path).map_err(|e| e.to_string())?,
        ))?;
        write_tar_entry(&mut file, &entry)?;
    }
    file.write_all(&[0; 1024]).map_err(|e| e.to_string())?;
    Ok(())
}
#[cfg(unix)]
fn write_tar_entry(out: &mut fs::File, entry: &TransferEntry) -> Result<(), String> {
    let name = std::str::from_utf8(&entry.path).map_err(|e| e.to_string())?;
    if name.len() > 100 {
        return Err(format!("ustar path too long: {name}"));
    }
    let mut h = [0u8; 512];
    h[..name.len()].copy_from_slice(name.as_bytes());
    octal(&mut h[100..108], entry.mode as u64);
    octal(&mut h[108..116], 0);
    octal(&mut h[116..124], 0);
    octal(&mut h[124..136], entry.data.len() as u64);
    octal(&mut h[136..148], 0);
    h[148..156].fill(b' ');
    h[156] = b'0';
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    let sum: u64 = h.iter().map(|b| *b as u64).sum();
    octal(&mut h[148..156], sum);
    out.write_all(&h)
        .and_then(|_| out.write_all(&entry.data))
        .map_err(|e| e.to_string())?;
    let pad = (512 - entry.data.len() % 512) % 512;
    out.write_all(&vec![0; pad]).map_err(|e| e.to_string())
}
#[cfg(unix)]
fn octal(field: &mut [u8], value: u64) {
    let text = format!("{:0width$o}\0", value, width = field.len() - 1);
    field.copy_from_slice(&text.as_bytes()[text.len() - field.len()..]);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn path_policy_rejects_unsafe_components() {
        assert!(validate_path(Path::new("../escape")).is_err());
        assert!(validate_path(Path::new("/absolute")).is_err());
        assert!(validate_path(Path::new(".secret")).is_err());
        assert!(validate_path(Path::new(".git/hooks/x")).is_err());
        assert!(validate_path(Path::new("src/main.rs")).is_ok());
    }
}
