#![cfg(unix)]

use std::{fs, os::unix::fs::PermissionsExt, process::Command};

use tempfile::TempDir;

#[test]
fn pgo_staging_uses_private_permissions_and_disables_ambient_python_imports() {
    let tools = TempDir::new().unwrap();
    let python = tools.path().join("python");
    fs::write(tools.path().join("monty"), []).unwrap();
    fs::write(
        &python,
        "#!/bin/sh\n/usr/bin/find \"$4\" -prune -perm 700 -exec /bin/echo \"private $1\" ';'\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&python, fs::Permissions::from_mode(0o700)).unwrap();

    let output = Command::new("/bin/sh")
        .args(["-c", "umask 0002; exec \"$1\"", "sh", env!("CARGO_BIN_EXE_monty-pgo")])
        .env("PATH", tools.path())
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout.lines().last(), Some("private -BEs"));
}
