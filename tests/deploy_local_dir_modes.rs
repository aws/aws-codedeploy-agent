//! `deploy-local` creates destination directories, including missing parents,
//! with mode 0755, as a service deployment does, whatever the caller's umask.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

const AGENT: &str = env!("CARGO_BIN_EXE_codedeploy-agent");

fn mode(path: &Path) -> String {
    format!("{:o}", fs::metadata(path).unwrap().permissions().mode() & 0o777)
}

#[test]
fn deploy_local_creates_destination_dirs_0755() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let bundle = root.join("bundle");
    let dest = root.join("dest/var/www/permtest");
    fs::create_dir_all(bundle.join("sub")).unwrap();
    fs::write(bundle.join("hello.txt"), "hi\n").unwrap();
    fs::write(bundle.join("sub/x.txt"), "x\n").unwrap();
    fs::set_permissions(bundle.join("hello.txt"), fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(
        bundle.join("appspec.yml"),
        format!(
            "version: 0.0\nos: linux\nfiles:\n  - source: /\n    destination: {}\n",
            dest.display()
        ),
    )
    .unwrap();
    let config = root.join("agent.yml");
    fs::write(
        &config,
        format!(
            "---\n:root_dir: {r}/root\n:log_dir: {r}/log\n:pid_dir: {r}/root/.pid\n",
            r = root.display()
        ),
    )
    .unwrap();

    let out = Command::new("sh")
        .args(["-c", "umask 077 && exec \"$0\" \"$@\"", AGENT])
        .arg("deploy-local")
        .arg("--config-file")
        .arg(&config)
        .arg("--bundle-location")
        .arg(&bundle)
        .args(["--type", "directory", "-g", "dg"])
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "deploy-local failed: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    for dir in [
        root.join("dest"),
        root.join("dest/var/www"),
        dest.clone(),
        dest.join("sub"),
    ] {
        assert_eq!(mode(&dir), "755", "{}", dir.display());
    }
    assert_eq!(mode(&dest.join("hello.txt")), "644");
}
