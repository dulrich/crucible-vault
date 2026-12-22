//! `cv vault apply` as a process: exit code and output when no daemon runs. What the daemon
//! answers is tested in the crate (`vault_apply_daemon_tests.rs`).
use std::path::Path;
use std::process::{Command, Output};

fn cv(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cv"))
        .args(args)
        .current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", dir)
        .env("CV_VAULT", dir.join("repo/vault"))
        .env("CV_SOCKET", dir.join("none.sock"))
        .output()
        .expect("spawn cv")
}

#[test]
fn without_a_daemon_it_says_try_later() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::create_dir_all(dir.join("repo/vault")).unwrap();
    std::fs::write(dir.join("repo/vault/a.md"), "a\n").unwrap();
    for args in [
        &["init", "-q"][..],
        &["add", "-A"],
        &[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-qm",
            "c",
        ],
    ] {
        let git = Command::new("git")
            .arg("-C")
            .arg(dir.join("repo"))
            .args(args)
            .env("HOME", dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(git.status.success(), "{git:?}");
    }
    for (args, code, err) in [
        (
            &["vault", "apply", "HEAD"][..],
            75,
            "cv: not now: the daemon is not running\n",
        ),
        (
            &["vault", "apply", "nothing"],
            1,
            "cv: git rev-parse: exit status 1\n",
        ),
        (&["vault", "apply"], 2, "usage:\n"),
        (&["vault", "apply", "--force"], 2, "usage:\n"),
        (&["vault", "apply", "HEAD", "HEAD"], 2, "usage:\n"),
    ] {
        let out = cv(dir, args);
        assert_eq!(out.status.code(), Some(code), "{args:?}: {out:?}");
        assert!(out.stdout.is_empty(), "{args:?}: {out:?}");
        let text = String::from_utf8_lossy(&out.stderr);
        assert!(text.starts_with(err), "{args:?}: {text}");
        assert!(code == 2 || text == err, "{args:?}: {text}");
    }
}
