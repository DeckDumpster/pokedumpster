//! sp-q9pm46: the exit status of `deploy/nessie-backup.sh`.
//!
//! This spawns the shell wrapper — the justified exception to
//! law-a-unit-test-calls-no-binary: the subject is the wrapper's exit status, which exists
//! only by running it. Fake `podman`, `systemctl` and `curl` keep it off the network and
//! off podman.

use std::path::{Path, PathBuf};
use std::process::Command;

struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(dir.path().join("home/.config/pkdump")).unwrap();
        let script = |name: &str, body: &str| {
            let p = bin.join(name);
            std::fs::write(&p, format!("#!/usr/bin/env bash\n{body}\n")).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        script(
            "podman",
            r#"[ "$1" = run ] && exit "${FAKE_RUN_RC:-0}"; exit 0"#,
        );
        script("systemctl", "exit 0");
        script(
            "curl",
            r#"printf '%s\n' "$*" >>"$FAKE_CURL_LOG"; printf '%s' "${FAKE_HTTP_CODE:-200}""#,
        );
        std::fs::write(
            dir.path().join("lake.env"),
            "PKDUMP_NESSIE_BACKUP_URL=s3://backups-bucket/nessie\nPKDUMP_LAKE_S3_BUCKET=lake-bucket\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("n.container"),
            "[Container]\nImage=ghcr.io/projectnessie/nessie:0.104.0\nVolume=%h/n:/nessie:Z\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("auth.json"),
            r#"{"auths":{"ghcr.io":{"auth":"eDp5"}}}"#,
        )
        .unwrap();
        Env { dir }
    }

    fn curl_log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("curl.log")).unwrap_or_default()
    }

    /// Run the wrapper; `stale` points REGISTRY_AUTH_FILE at a saved ghcr.io login,
    /// `lake` at a lake.env that exists.
    fn run(&self, mode: &str, run_rc: u8, http: &str, stale: bool, lake: bool) -> i32 {
        let d = self.dir.path();
        let script: PathBuf =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/nessie-backup.sh");
        let path = format!(
            "{}:{}",
            d.join("bin").display(),
            std::env::var("PATH").unwrap()
        );
        let out = Command::new("bash")
            .arg(script)
            .args(["x", mode])
            .env("PATH", path)
            .env("HOME", d.join("home"))
            .env("TMPDIR", d)
            .env("XDG_RUNTIME_DIR", d)
            .env(
                "PKDUMP_LAKE_ENV",
                if lake {
                    d.join("lake.env")
                } else {
                    d.join("missing.env")
                },
            )
            .env("PKDUMP_NESSIE_QUADLET", d.join("n.container"))
            .env("PKDUMP_ALERTS_ENV", "/nonexistent")
            .env(
                "REGISTRY_AUTH_FILE",
                if stale {
                    d.join("auth.json")
                } else {
                    d.join("no-auth.json")
                },
            )
            .env("FAKE_RUN_RC", run_rc.to_string())
            .env("FAKE_HTTP_CODE", http)
            .env("FAKE_CURL_LOG", d.join("curl.log"))
            .output()
            .unwrap();
        out.status.code().unwrap()
    }
}

#[test]
fn check_exits_zero_on_a_fresh_backup_with_a_stale_login() {
    let e = Env::new();
    assert_eq!(e.run("check", 0, "403", true, true), 0);
}

#[test]
fn check_exits_with_the_backup_verdict() {
    for rc in [3u8, 4] {
        let e = Env::new();
        assert_eq!(e.run("check", rc, "200", false, true), i32::from(rc));
    }
}

#[test]
fn registry_login_fails_on_a_stale_login_without_a_lake() {
    let e = Env::new();
    assert_eq!(e.run("registry-login", 0, "403", true, false), 1);
    assert!(e.curl_log().contains("ghcr.io/token"), "{}", e.curl_log());
}

#[test]
fn registry_login_passes_on_a_live_or_absent_login() {
    let e = Env::new();
    assert_eq!(e.run("registry-login", 0, "200", true, false), 0);
    let e = Env::new();
    assert_eq!(e.run("registry-login", 0, "403", false, false), 0);
    assert!(!e.curl_log().contains("ghcr.io/token"));
}
