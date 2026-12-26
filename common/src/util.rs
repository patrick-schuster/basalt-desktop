//! Small things both binaries need: files written whole or private, random tokens.
use std::io::Write;
use std::path::Path;

/// Write a file through a temporary one, so a reader never sees half of it.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    replace(path, bytes, |_| Ok(()))
}

/// Write a secret readable only by this user: mode 0600 on Unix, and on Windows an access list with this user alone.
/// The file is restricted while it is still empty.
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    replace(path, bytes, |tmp| restrict(tmp).map_err(|e| format!("{}: could not restrict access: {e}", path.display())))
}

/// Read a secret of [`write_private`]. On Windows, a secret this user owns but may not read has an access list made for
/// another account: it gets this user's, so the certificate, the paired devices and the engine key are kept.
pub fn read_private(path: &Path) -> std::io::Result<Vec<u8>> {
    match std::fs::read(path) {
        // Only the file's owner may change its list, so another user's file stays unreadable.
        #[cfg(windows)]
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && restrict(path).is_ok() => std::fs::read(path),
        read => read,
    }
}

/// [`read_private`] for a secret that is text.
pub fn read_private_text(path: &Path) -> std::io::Result<String> {
    String::from_utf8(read_private(path)?).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// Write `path` through a temporary file beside it, which `prepare` gets before the bytes go in.
fn replace(path: &Path, bytes: &[u8], prepare: impl FnOnce(&Path) -> Result<(), String>) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    prepare(tmp.path())?;
    tmp.write_all(bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    tmp.persist(path).map(|_| ()).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(unix)]
fn restrict(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(windows)]
use crate::acl::restrict;

/// 32 random bytes as hex.
pub fn random_token() -> String {
    let b: [u8; 32] = rand::random();
    hex_encode(&b)
}

fn hex_encode(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[test]
fn atomic_writes_preserve_existing_temporary_files() {
    let dir = tempfile::tempdir().unwrap();
    let sibling = dir.path().join("draft.tmp");
    std::fs::write(&sibling, "keep").unwrap();
    let file = dir.path().join("draft.md");
    write_atomic(&file, b"first").unwrap();
    write_atomic(&file, b"second").unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), b"second");
    assert_eq!(std::fs::read(&sibling).unwrap(), b"keep");
}

#[cfg(unix)]
#[test]
fn a_private_file_is_only_this_users() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("owner.token");
    std::fs::write(&file, "old").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    write_private(&file, b"secret").unwrap();
    assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(read_private_text(&file).unwrap(), "secret");
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::process::Command;

    /// The access list as PowerShell reads it back: whether it is cut off from the folder's, then a line per entry.
    fn list(path: &Path) -> String {
        let script = "$a = [IO.File]::GetAccessControl($env:FILE, 'Access')
            $a.AreAccessRulesProtected
            $a.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier]) |
                % { \"$($_.IdentityReference) $($_.AccessControlType) $($_.FileSystemRights)\" }";
        let out = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("FILE", path)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().replace('\r', "")
    }

    /// This user alone, by the SID `whoami` prints.
    fn only_me() -> String {
        let out = Command::new("whoami").args(["/user", "/fo", "csv", "/nh"]).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let sid = text.trim().trim_matches('"').rsplit('"').next().unwrap();
        assert!(sid.starts_with("S-1-5-"), "{text}");
        format!("True\n{sid} Allow FullControl\n")
    }

    /// `icacls` resolves the name in USERNAME; when that is also the computer's name it finds the computer. The test
    /// runs itself with such a USERNAME.
    #[test]
    fn a_user_named_like_the_computer_can_read_the_secret() {
        const FILE: &str = "BASALT_TEST_PRIVATE_FILE";
        if let Some(file) = std::env::var_os(FILE) {
            write_private(Path::new(&file), b"secret").unwrap();
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("owner.token");
        // once as a new file, once over the old one
        for _ in 0..2 {
            let out = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "util::windows_tests::a_user_named_like_the_computer_can_read_the_secret"])
                .env(FILE, &file)
                .env("USERNAME", std::env::var_os("COMPUTERNAME").unwrap())
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
            assert_eq!(std::fs::read(&file).unwrap(), b"secret");
            assert_eq!(list(&file), only_me());
        }
    }

    #[test]
    fn a_secret_with_another_accounts_list_is_given_back_to_its_owner() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("key.der");
        std::fs::write(&file, "secret").unwrap();
        // the Guests group alone
        let out = Command::new("icacls").arg(&file).args(["/inheritance:r", "/grant:r", "*S-1-5-32-546:F"]).output();
        assert!(out.unwrap().status.success());
        assert_eq!(std::fs::read(&file).unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(read_private(&file).unwrap(), b"secret");
        assert_eq!(list(&file), only_me());
        // a secret that is readable keeps the list it has
        assert!(Command::new("icacls").arg(&file).args(["/grant", "*S-1-5-18:R"]).output().unwrap().status.success());
        let shared = list(&file);
        assert_eq!(read_private(&file).unwrap(), b"secret");
        assert_eq!(list(&file), shared);
        let gone = read_private(&dir.path().join("none")).unwrap_err();
        assert_eq!(gone.kind(), std::io::ErrorKind::NotFound);
    }
}
