#[path = "../src/tar.rs"]
mod tar;

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn runtime_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("runtime")
}

#[test]
fn login_uses_the_configured_image_and_private_directory_exclusively() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let cfg = root.join("server.toml");
    let mut config: toml::Value = toml::from_str(include_str!("../server.example.toml")).unwrap();
    config["model"] = "demo".into();
    config["repositories"] = toml::from_str("'42' = 'demo/kernel'").unwrap();
    config["review_tool"]["directory"] = ".".into();
    config["review_tool"]["guidelines_dir"] = ".".into();
    config["review_tool"]["entrypoint"] = "podman".into();
    fs::write(&cfg, toml::to_string(&config).unwrap()).unwrap();
    fs::write(root.join("bearer"), "x".repeat(64)).unwrap();
    fs::set_permissions(root.join("bearer"), fs::Permissions::from_mode(0o600)).unwrap();
    let podman = root.join("podman");
    fs::write(&podman, r#"#!/bin/bash
set -eu
case "$*" in
    info*) echo true ;;
    *--entrypoint=bash*) echo test-cli ;;
    *--entrypoint=codex*)
        [[ $* == *"$ROOT/login:/login:rw"* && $* == *"$IMAGE"* && $* == *"login --device-auth" ]]
        echo '{"auth_mode":"chatgpt","tokens":{"access_token":"test","refresh_token":"test"}}' > "$ROOT/login/auth.json" ;;
    *) exit 1 ;;
esac
"#).unwrap();
    fs::set_permissions(&podman, fs::Permissions::from_mode(0o700)).unwrap();
    let mut login = Command::new(env!("CARGO_BIN_EXE_review-server"));
    login
        .arg("login")
        .arg("--config")
        .arg(&cfg)
        .env("PATH", root)
        .env("ROOT", root)
        .env("IMAGE", config["image"].as_str().unwrap());
    let output = login.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::metadata(root.join("login/auth.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let lock = fs::File::open(root.join("state/lock")).unwrap();
    lock.try_lock().unwrap();
    let output = login.output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("another server"));
}

fn run_git(dir: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> String {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir).args(args);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("failed to run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn build_tar_entry(name: &str, typeflag: u8, content: &[u8]) -> Vec<u8> {
    let mut header = [0u8; 512];
    let name_bytes = name.as_bytes();
    header[..name_bytes.len()].copy_from_slice(name_bytes);
    header[100..108].copy_from_slice(b"0000644\0");
    header[108..116].copy_from_slice(b"0000000\0");
    header[116..124].copy_from_slice(b"0000000\0");
    let size_octal = format!("{:011o}\0", content.len());
    header[124..136].copy_from_slice(size_octal.as_bytes());
    header[136..148].copy_from_slice(b"00000000000\0");
    header[148..156].fill(b' ');
    header[156] = typeflag;
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    let checksum: u32 = header.iter().map(|&b| u32::from(b)).sum();
    let chk = format!("{checksum:06o}\0 ");
    header[148..156].copy_from_slice(chk.as_bytes());

    let mut out = Vec::with_capacity(512 + ((content.len() + 511) & !511));
    out.extend_from_slice(&header);
    out.extend_from_slice(content);
    let pad = (512 - (content.len() % 512)) % 512;
    out.resize(out.len() + pad, 0);
    out
}

fn build_tar(entries: &[(&str, u8, &[u8])]) -> Vec<u8> {
    let mut archive = Vec::new();
    for &(name, kind, content) in entries {
        archive.extend_from_slice(&build_tar_entry(name, kind, content));
    }
    archive.resize(archive.len() + 1024, 0);
    archive
}

#[test]
fn saved_bundle_checks_both_commits_without_a_skill() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path();
    let repo = state.join("repo");
    fs::create_dir(&repo).unwrap();

    run_git(&repo, &["init", "-q", "-b", "target"], &[]);
    fs::write(repo.join("README"), "base").unwrap();
    run_git(&repo, &["add", "."], &[]);
    run_git(
        &repo,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.org",
            "commit",
            "-qm",
            "base",
        ],
        &[],
    );
    let target = run_git(&repo, &["rev-parse", "HEAD"], &[]);
    run_git(&repo, &["switch", "-qc", "review"], &[]);
    run_git(
        &repo,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.org",
            "commit",
            "--allow-empty",
            "-qm",
            "review",
        ],
        &[],
    );
    let head = run_git(&repo, &["rev-parse", "HEAD"], &[]);
    let mirror = state.join("private.git");
    run_git(
        &repo,
        &[
            "clone",
            "-q",
            "--mirror",
            repo.to_str().unwrap(),
            mirror.to_str().unwrap(),
        ],
        &[],
    );

    let capture_sh = runtime_dir().join("capture.sh");
    let base_args = [
        capture_sh.to_str().unwrap(),
        state.to_str().unwrap(),
        "request",
        "test/base",
        "test/source",
        &target,
    ];

    let captured = Command::new("bash")
        .args(base_args)
        .args([&head, mirror.to_str().unwrap(), mirror.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        captured.status.success(),
        "capture failed: {}",
        String::from_utf8_lossy(&captured.stderr)
    );
    assert_eq!(String::from_utf8(captured.stdout).unwrap().trim(), target);
    assert!(state.join("request.bundle").is_file());

    let restored = Command::new("bash")
        .args(base_args)
        .arg(&head)
        .output()
        .unwrap();
    assert!(
        restored.status.success(),
        "restore failed: {}",
        String::from_utf8_lossy(&restored.stderr)
    );
    assert_eq!(String::from_utf8(restored.stdout).unwrap().trim(), target);

    let wrong = Command::new("bash")
        .args(base_args)
        .arg(&target)
        .output()
        .unwrap();
    assert!(!wrong.status.success());

    // Incremental cache reuses already-fetched commits without hitting remote/mirror again
    assert!(state.join("git-cache/test/base.git/objects").is_dir());
    fs::remove_dir_all(&mirror).unwrap();
    let cached = Command::new("bash")
        .args([
            capture_sh.to_str().unwrap(),
            state.to_str().unwrap(),
            "request2",
            "test/base",
            "test/source",
            &target,
            &head,
        ])
        .output()
        .unwrap();
    assert!(
        cached.status.success(),
        "cached capture failed: {}",
        String::from_utf8_lossy(&cached.stderr)
    );
    assert_eq!(String::from_utf8(cached.stdout).unwrap().trim(), target);
    assert!(state.join("request2.bundle").is_file());
}

#[test]
fn only_a_single_regular_report_can_leave_the_container() {
    let ok = build_tar(&[("review.md", b'0', b"summary")]);
    assert_eq!(
        tar::extract_single_file(&ok, "review.md", 2 * 1024 * 1024, true).unwrap(),
        b"summary"
    );

    let oversized = vec![b'x'; 2 * 1024 * 1024 + 1];
    let cases: Vec<Vec<(&str, u8, &[u8])>> = vec![
        vec![("other", b'0', b"x")],
        vec![("review.md", b'2', b"")],
        vec![("review.md", b'0', b"x"), ("extra", b'0', b"x")],
        vec![("review.md", b'0', &oversized)],
        vec![("review.md", b'0', b"")],
    ];
    for entries in cases {
        let archive = build_tar(&entries);
        assert!(tar::extract_single_file(&archive, "review.md", 2 * 1024 * 1024, true).is_err());
    }
}

#[test]
fn malformed_archive_sizes_cannot_wrap() {
    let mut binary = build_tar(&[("review.md", b'0', b"ok")]);
    binary[124] = 0x81;
    binary[125..135].fill(0);
    binary[135] = 2;
    binary[148..156].fill(b' ');
    let sum: usize = binary[..512].iter().map(|b| usize::from(*b)).sum();
    binary[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    let pax = build_tar(&[
        ("pax", b'x', b"29 size=18446744073709551104\n"),
        ("review.md", b'0', b"ok"),
    ]);
    for archive in [binary, pax] {
        assert!(tar::extract_single_file(&archive, "review.md", 1024, true).is_err());
    }
}

struct ReviewToolHarness {
    _temp: tempfile::TempDir,
    root: PathBuf,
    source: PathBuf,
    work: PathBuf,
    target: String,
    env: HashMap<String, String>,
}

impl ReviewToolHarness {
    const SKILL: &'static str = ".agents/skills/aster-code-review";

    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_owned();
        let source = root.join("source");
        let work = root.join("work");
        fs::create_dir(&source).unwrap();
        fs::create_dir_all(work.join(Self::SKILL)).unwrap();

        let mut env: HashMap<String, String> = std::env::vars().collect();
        env.insert("GIT_CONFIG_GLOBAL".into(), "/dev/null".into());
        env.insert("GIT_CONFIG_NOSYSTEM".into(), "1".into());

        let harness = Self {
            _temp: temp,
            root,
            source,
            work,
            target: String::new(),
            env,
        };
        harness.git(&["init", "-q", "-b", "target"]);
        fs::write(harness.source.join("README"), "base\n").unwrap();
        harness
    }

    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(&self.source)
            .env_clear()
            .envs(&self.env)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn commit(&self, title: &str) -> String {
        self.git(&["add", "."]);
        self.git(&[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.org",
            "commit",
            "-qm",
            title,
        ]);
        self.git(&["rev-parse", "HEAD"])
    }

    fn start_pr(&mut self) {
        self.target = self.commit("base");
        self.git(&["switch", "-qc", "review"]);
    }

    fn shell(&self, command: &str, args: &[&str]) -> String {
        let checkout = runtime_dir().join("checkout.sh");
        let script = format!("source \"$1\"; shift; {command}");
        let out = Command::new("bash")
            .args(["-euc", &script, "test", checkout.to_str().unwrap()])
            .args(args)
            .current_dir(&self.work)
            .env_clear()
            .envs(&self.env)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "shell `{command}` failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn checkout(&self) {
        fs::write(self.source.join("README"), "review this change\n").unwrap();
        let head = self.commit("change under review");
        let bundle = self.root.join("snapshot.bundle");
        self.git(&[
            "bundle",
            "create",
            bundle.to_str().unwrap(),
            "refs/heads/target",
            "refs/heads/review",
        ]);
        self.shell(
            "prepare_checkout \"$@\"",
            &[bundle.to_str().unwrap(), &head, &self.target, &self.target],
        );
    }

    fn install_probe(&self) {
        let probe = self.work.join(Self::SKILL).join("review.sh");
        fs::write(
            &probe,
            "#!/usr/bin/env bash\n\
             set -euo pipefail\n\
             mode=$1 target=$2 report=$3 flag=$4\n\
             test \"$mode\" = diff\n\
             test \"$flag\" = --per-persona-context=auto\n\
             printf 'SERVER: %s' \"$(cat README)\" > \"$report\"\n\
             printf '\\n' >> \"$report\"\n",
        )
        .unwrap();
        fs::set_permissions(&probe, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn pr_changes_tool_but_only_server_entry_runs() {
    let mut h = ReviewToolHarness::new();
    fs::create_dir_all(h.source.join(ReviewToolHarness::SKILL)).unwrap();
    fs::write(
        h.source.join(ReviewToolHarness::SKILL).join("review.sh"),
        "PRIOR VERSION\n",
    )
    .unwrap();
    h.start_pr();
    fs::write(
        h.source.join(ReviewToolHarness::SKILL).join("review.sh"),
        "PR VERSION\n",
    )
    .unwrap();
    fs::create_dir(h.source.join(".codex")).unwrap();
    fs::write(h.source.join(".codex/config.toml"), "not server config").unwrap();
    fs::write(h.source.join("AGENTS.md"), "not server instructions").unwrap();
    h.install_probe();
    h.checkout();
    let report = h.root.join("report.md");
    h.shell(
        "run_review_tool \"$@\"",
        &["review.sh", &h.target, report.to_str().unwrap()],
    );
    assert_eq!(
        fs::read_to_string(&report).unwrap(),
        "SERVER: review this change\n"
    );
    let diff = h.shell("git diff \"$1\" HEAD -- .agents", &[&h.target]);
    assert!(diff.contains("+PR VERSION"));
    assert!(!h.work.join(".codex").exists());
    assert!(!h.work.join("AGENTS.md").exists());
}

#[test]
fn pr_agents_symlink_cannot_choose_tool() {
    let mut h = ReviewToolHarness::new();
    h.start_pr();
    fs::create_dir(h.source.join("elsewhere")).unwrap();
    fs::write(h.source.join("elsewhere/README"), "PR file").unwrap();
    symlink("elsewhere", h.source.join(".agents")).unwrap();
    h.install_probe();
    h.checkout();
    assert!(!fs::symlink_metadata(h.work.join(".agents"))
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(h.shell("git show HEAD:.agents", &[]), "elsewhere");
    let report = h.root.join("report.md");
    h.shell(
        "run_review_tool \"$@\"",
        &["review.sh", &h.target, report.to_str().unwrap()],
    );
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let dest = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir_recursive(&entry.path(), &dest);
        } else {
            fs::copy(entry.path(), dest).unwrap();
        }
    }
}

#[test]
fn installed_skill_reads_real_diff_and_server_rules_without_a_model() {
    let Ok(skill_dir) = std::env::var("ASTER_TEST_SKILL_DIR") else {
        return;
    };
    if skill_dir.is_empty() {
        return;
    }
    let mut h = ReviewToolHarness::new();
    h.start_pr();
    let tool = fs::canonicalize(skill_dir).unwrap();
    copy_dir_recursive(&tool, &h.work.join(ReviewToolHarness::SKILL));
    h.checkout();
    let guideline_root = tool
        .ancestors()
        .nth(3)
        .expect("expected skill under .agents/skills/<name>");
    h.env.insert(
        "ACR_GUIDELINE_ROOT".into(),
        guideline_root.to_str().unwrap().to_owned(),
    );
    h.shell(
        "\"$PWD/.agents/skills/aster-code-review/scripts/resolve_target.sh\" \"diff $1 result.md\" > input",
        &[&h.target],
    );
    let prompt = h.shell(
        "\"$PWD/.agents/skills/aster-code-review/scripts/build_pass_prompt.sh\" input security",
        &[],
    );
    assert!(prompt.contains("+review this change"));
    assert!(prompt.contains("--- guideline page (book/src/to-contribute/coding-guidelines/"));
    let profile = h.root.join("profile");
    fs::create_dir(&profile).unwrap();
    fs::write(
        profile.join("profile.json"),
        r#"{"command":["printf","%s","{prompt}"]}"#,
    )
    .unwrap();
    h.env.insert(
        "ACR_AGENT_PROFILE".into(),
        profile.to_str().unwrap().to_owned(),
    );
    let review_md = h.root.join("review.md");
    let args = h.shell(
        "run_review_tool \"$@\"",
        &[
            "aster_code_review.sh",
            &h.target,
            review_md.to_str().unwrap(),
        ],
    );
    assert!(args.contains(&format!("diff {}", h.target)));
}

fn which(program: &str) -> PathBuf {
    let out = Command::new("which").arg(program).output().unwrap();
    assert!(out.status.success(), "which {program} failed");
    PathBuf::from(String::from_utf8(out.stdout).unwrap().trim())
}

struct ImagePreflightHarness {
    _temp: tempfile::TempDir,
    binaries: PathBuf,
    home: PathBuf,
    codex_home: PathBuf,
}

impl ImagePreflightHarness {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let binaries = root.join("bin");
        fs::create_dir(&binaries).unwrap();
        for (name, target) in [
            ("mkdir", which("mkdir")),
            ("git", PathBuf::from("/bin/true")),
            ("jq", PathBuf::from("/bin/true")),
            ("python3", which("python3")),
        ] {
            symlink(target, binaries.join(name)).unwrap();
        }
        Self {
            home: root.join("home"),
            codex_home: root.join("codex"),
            binaries,
            _temp: temp,
        }
    }

    fn install_cli(&self) {
        let cli = self.binaries.join("codex");
        fs::write(
            &cli,
            "#!/bin/sh\ncase \"$*\" in\n\
               \"exec --help\") exit \"${EXEC_STATUS:-0}\";;\n\
               \"--version\") echo \"$BUNDLED_VERSION\";;\n\
               *) exit 2;;\n\
             esac\n",
        )
        .unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn probe(&self, extra_env: &[(&str, &str)]) -> Output {
        let check_image = runtime_dir().join("check_image.sh");
        let mut cmd = Command::new("/bin/bash");
        cmd.arg(check_image)
            .env_clear()
            .env("PATH", &self.binaries)
            .env("HOME", &self.home)
            .env("CODEX_HOME", &self.codex_home);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    }
}

#[test]
fn reports_whichever_version_the_image_contains() {
    let h = ImagePreflightHarness::new();
    h.install_cli();
    for version in ["codex-cli 1.2.3", "codex-cli 4.5.6"] {
        let out = h.probe(&[("BUNDLED_VERSION", version)]);
        assert!(
            out.status.success(),
            "preflight failed for {version}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), version);
    }
}

#[test]
fn missing_or_unusable_cli_stops_preflight() {
    let h = ImagePreflightHarness::new();
    assert!(!h.probe(&[]).status.success());
    h.install_cli();
    let out = h.probe(&[
        ("EXEC_STATUS", "1"),
        ("BUNDLED_VERSION", "should not be printed"),
    ]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
}

fn run_subscription_job(refresh_script: &str) -> (Output, PathBuf, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.keep();
    let work = root.join("work");
    let login = root.join("login");
    fs::create_dir_all(work.join("repo")).unwrap();
    fs::create_dir(&login).unwrap();
    let auth = login.join("auth.json");
    fs::write(&auth, r#"{"session":"original"}"#).unwrap();
    fs::set_permissions(&auth, fs::Permissions::from_mode(0o600)).unwrap();

    let job_sh = fs::read_to_string(runtime_dir().join("job.sh"))
        .unwrap()
        .replace("/work/", &format!("{}/", work.display()))
        .replace("/run/review-login", login.to_str().unwrap());
    let stubs =
        format!("prepare_checkout() {{ :; }}\nrun_review_tool() {{\n{refresh_script}\n}}\n");
    let out = Command::new("bash")
        .args([
            "-c",
            &format!("{stubs}{job_sh}"),
            "job",
            "head",
            "target",
            "base",
            "entry",
        ])
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("REVIEW_MODEL", "test-model")
        .output()
        .unwrap();
    (out, root, auth)
}

#[test]
fn container_uses_isolated_private_auth_copy_without_mutating_host() {
    let (out, root, auth) = run_subscription_job(
        r#"test ! -L "$CODEX_HOME/auth.json" && printf '{"session":"mutated-in-container"}' > "$CODEX_HOME/auth.json""#,
    );
    let work = root.join("work");
    assert!(
        out.status.success(),
        "job failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let config: toml::Value =
        toml::from_str(&fs::read_to_string(work.join("codex/config.toml")).unwrap()).unwrap();
    assert_eq!(config["model"].as_str(), Some("test-model"));
    assert_eq!(config["forced_login_method"].as_str(), Some("chatgpt"));
    assert_eq!(config["cli_auth_credentials_store"].as_str(), Some("file"));
    assert!(config.get("model_provider").is_none());
    // Host read-only auth.json must remain untouched
    let saved: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&auth).unwrap()).unwrap();
    assert_eq!(saved["session"], "original");
    assert_eq!(
        fs::metadata(&auth).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(work.join("codex/auth.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn empty_non_symlink_auth_does_not_mask_exit_code_75_or_77() {
    let (out75, root75, auth75) = run_subscription_job(
        "rm -f \"$CODEX_HOME/auth.json\"\n\
         : > \"$CODEX_HOME/auth.json\"\n\
         echo 'error: usage_limit_reached'\n\
         return 1",
    );
    assert_eq!(out75.status.code(), Some(75));
    assert_eq!(
        fs::read_to_string(&auth75).unwrap(),
        r#"{"session":"original"}"#
    );
    let _ = fs::remove_dir_all(root75);

    let (out77, root77, auth77) = run_subscription_job(
        "rm -f \"$CODEX_HOME/auth.json\"\n\
         : > \"$CODEX_HOME/auth.json\"\n\
         echo 'error: invalid_grant'\n\
         return 1",
    );
    assert_eq!(out77.status.code(), Some(77));
    assert_eq!(
        fs::read_to_string(&auth77).unwrap(),
        r#"{"session":"original"}"#
    );
    let _ = fs::remove_dir_all(root77);
}

#[test]
fn job_prefers_explicit_status_and_only_classifies_the_last_nonblank_line() {
    for (script, expected) in [
        ("echo 'error: invalid_grant'; return 0", 0),
        ("echo 'error: invalid_grant'; return 75", 75),
        ("echo 'error: usage_limit_reached'; return 77", 77),
        (
            "echo 'test_rate_limit_exceeded: converter failed'; return 1",
            1,
        ),
        (
            "echo 'error: token_expired'; echo 'converter failed'; return 1",
            1,
        ),
        ("echo 'error: invalid_grant in test'; return 1", 1),
        ("echo 'example error: insufficient_quota'; return 1", 1),
        ("printf 'ERROR: RATE_LIMIT_EXCEEDED  \\n \\t\\n'; return 1", 75),
        ("printf 'error: 401 Unauthorized' >&2; return 1", 77),
        ("return 42", 1),
    ] {
        let (out, root, _) = run_subscription_job(script);
        let _ = fs::remove_dir_all(root);
        assert_eq!(out.status.code(), Some(expected), "{script}");
    }
}
