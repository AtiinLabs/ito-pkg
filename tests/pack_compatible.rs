use anyhow::{Context, Result, ensure};
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use zip::ZipArchive;

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new() -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "ito-pkg-compatible-test-{}-{sequence}",
                std::process::id()
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error).context("Create test directory"),
            }
        }
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.test")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.test")
        .output()
        .context("Run git")?;
    ensure!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_string())
}

const LIB_OK: &str = "#[unsafe(no_mangle)]\npub extern \"C\" fn ito_abi_version() -> i32 { 3 }\n#[unsafe(no_mangle)]\npub extern \"C\" fn ito_supported_kinds() -> i32 { 1 }\n";

/// Writes the plugin `plugins/<dir>` as the given version, and commits it. Returns the commit.
fn commit_plugin(
    repo: &Path,
    dir: &str,
    id: &str,
    version: &str,
    min_app_version: &str,
    lib: &str,
) -> Result<String> {
    let plugin = repo.join("plugins").join(dir);
    fs::create_dir_all(plugin.join("src"))?;
    fs::write(
        plugin.join("Cargo.toml"),
        format!(
            "[package]\nname = \"{dir}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\ncrate-type = [\"cdylib\"]\n\n[workspace]\n"
        ),
    )?;
    fs::write(
        plugin.join("Cargo.lock"),
        format!("version = 4\n\n[[package]]\nname = \"{dir}\"\nversion = \"0.1.0\"\n"),
    )?;
    fs::write(
        plugin.join("manifest.json"),
        format!(
            r#"{{"id":"{id}","name":"{dir}","version":"{version}","min_app_version":"{min_app_version}","type":"manga"}}"#
        ),
    )?;
    fs::write(plugin.join("src/lib.rs"), lib)?;
    git(repo, &["add", "."])?;
    git(repo, &["commit", "-m", &format!("{dir} {version}")])?;
    git(repo, &["rev-parse", "HEAD"])
}

struct Fixture {
    scratch: ScratchDir,
    repo: PathBuf,
    output: PathBuf,
    /// Commits of foo: 1.0.0, 1.1.0, 1.1.0 again, 2.0.0.
    foo: [String; 4],
}

fn fixture(old_lib: &str) -> Result<Fixture> {
    let scratch = ScratchDir::new()?;
    let repo = scratch.0.join("repo");
    fs::create_dir(&repo)?;
    git(&repo, &["init", "--quiet"])?;
    let foo_1_0 = commit_plugin(&repo, "foo", "com.example.foo", "1.0.0", "1.0.0", old_lib)?;
    commit_plugin(&repo, "bar", "com.example.bar", "1.0.0", "1.0.0", LIB_OK)?;
    let foo_1_1 = commit_plugin(&repo, "foo", "com.example.foo", "1.1.0", "1.5.0", old_lib)?;
    // Touches foo without changing its version: this commit is the one kept for 1.1.0.
    let foo_1_1_again = commit_plugin(
        &repo,
        "foo",
        "com.example.foo",
        "1.1.0",
        "1.5.0",
        &format!("{old_lib}// touched\n"),
    )?;
    let foo_2_0 = commit_plugin(&repo, "foo", "com.example.foo", "2.0.0", "1.8.0", LIB_OK)?;
    commit_plugin(&repo, "bar", "com.example.bar", "1.1.0", "1.8.0", LIB_OK)?;
    Ok(Fixture {
        output: scratch.0.join("out"),
        repo,
        foo: [foo_1_0, foo_1_1, foo_1_1_again, foo_2_0],
        scratch,
    })
}

fn run(repo: &Path, output: &Path, oldest_app: &str, extra: &[&str]) -> Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_ito-pkg"))
        .args(["pack-compatible", "--plugins"])
        .arg(repo.join("plugins"))
        .arg("--output")
        .arg(output)
        .args(["--oldest-app-version", oldest_app])
        .args(extra)
        .env("CARGO_HOME", repo.join("cargo-home"))
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET_DIR")
        .env_remove("ITO_EXPECTED_ABI")
        .output()
        .context("Run ito-pkg pack-compatible")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn worktrees(repo: &Path) -> Result<usize> {
    Ok(git(repo, &["worktree", "list"])?.lines().count())
}

#[test]
fn dry_run_prints_one_line_per_version_a_supported_app_needs() -> Result<()> {
    let fixture = fixture(LIB_OK)?;
    let [foo_1_0, _, foo_1_1, _] = &fixture.foo;

    // 1.1.0 runs on 1.5.0, below the current 1.8.0, and 1.5.0 <= 1.7.0 ends the walk.
    let output = run(&fixture.repo, &fixture.output, "1.7.0", &["--dry-run"])?;
    assert!(output.status.success(), "{}", stderr(&output));
    // bar's current 1.1.0 needs 1.8.0 and its 1.0.0 needs 1.0.0, so bar yields its 1.0.0.
    let lines: Vec<String> = stdout(&output).lines().map(str::to_string).collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("com.example.bar 1.0.0 1.0.0 ")),
        "{lines:?}"
    );
    assert!(
        lines.contains(&format!("com.example.foo 1.1.0 1.5.0 {foo_1_1}")),
        "the last commit of 1.1.0 is expected in {lines:?}"
    );

    // Supporting Ito 1.0.0 also needs foo 1.0.0.
    let output = run(&fixture.repo, &fixture.output, "1.0.0", &["--dry-run"])?;
    assert!(
        stdout(&output).contains(&format!("com.example.foo 1.0.0 1.0.0 {foo_1_0}")),
        "{}",
        stdout(&output)
    );
    assert_eq!(stdout(&output).lines().count(), 3);

    assert!(!fixture.output.exists(), "a dry run writes nothing");
    assert_eq!(worktrees(&fixture.repo)?, 1);
    Ok(())
}

#[test]
fn a_shallow_clone_is_refused() -> Result<()> {
    let fixture = fixture(LIB_OK)?;
    let clone = fixture.scratch.0.join("clone");
    git(
        &fixture.scratch.0,
        &[
            "clone",
            "--quiet",
            "--depth",
            "1",
            &format!("file://{}", fixture.repo.display()),
            &clone.display().to_string(),
        ],
    )?;
    let output = run(&clone, &fixture.output, "1.7.0", &["--dry-run"])?;
    assert!(!output.status.success());
    assert!(stderr(&output).contains("shallow"), "{}", stderr(&output));
    Ok(())
}

#[test]
fn builds_the_old_version_skips_a_present_one_and_leaves_no_worktree() -> Result<()> {
    let fixture = fixture(LIB_OK)?;
    let output = run(
        &fixture.repo,
        &fixture.output,
        "1.7.0",
        &["--expect-abi", "3"],
    )?;
    assert!(output.status.success(), "{}", stderr(&output));

    let package = fixture.output.join("com.example.foo-v1.1.0.ito");
    let mut archive = ZipArchive::new(fs::File::open(&package)?)?;
    let mut manifest = String::new();
    archive
        .by_name("manifest.json")?
        .read_to_string(&mut manifest)?;
    let manifest: serde_json::Value = serde_json::from_str(&manifest)?;
    assert_eq!(manifest["version"], "1.1.0");
    assert_eq!(manifest["min_app_version"], "1.5.0");
    assert_eq!(manifest["abi"], 3);
    assert!(fixture.output.join("com.example.bar-v1.0.0.ito").exists());
    // Only older versions are built, never the current one.
    assert!(!fixture.output.join("com.example.foo-v2.0.0.ito").exists());
    assert_eq!(worktrees(&fixture.repo)?, 1, "worktrees are removed");
    assert!(!fixture.repo.join("plugins/foo/foo.ito").exists());

    // A file for this id and version is kept as is, as a CI cache would leave it.
    fs::remove_file(&package)?;
    let kept = fixture.output.join("kept.ito");
    {
        use std::io::Write;
        let mut zip = zip::ZipWriter::new(fs::File::create(&kept)?);
        zip.start_file("manifest.json", zip::write::SimpleFileOptions::default())?;
        zip.write_all(br#"{"id":"com.example.foo","name":"x","version":"1.1.0","min_app_version":"1.5.0","type":"manga"}"#)?;
        zip.finish()?;
    }
    fs::rename(&kept, &package)?;
    let before = fs::read(&package)?;
    let output = run(
        &fixture.repo,
        &fixture.output,
        "1.7.0",
        &["--expect-abi", "3"],
    )?;
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        fs::read(&package)?,
        before,
        "a present version is not rebuilt"
    );
    Ok(())
}

#[test]
fn prune_removes_packages_the_plan_no_longer_selects() -> Result<()> {
    let fixture = fixture(LIB_OK)?;
    fs::create_dir_all(&fixture.output)?;
    let leftovers = [
        "com.example.removed-v1.0.0.ito",
        "com.example.foo-v2.0.0.ito",
    ];
    for name in leftovers {
        fs::write(fixture.output.join(name), "from an earlier run")?;
    }
    fs::write(fixture.output.join("notes.txt"), "not a package")?;

    // Without the flag nothing else in the directory is touched.
    let output = run(&fixture.repo, &fixture.output, "1.7.0", &[])?;
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(leftovers.iter().all(|n| fixture.output.join(n).exists()));

    let output = run(&fixture.repo, &fixture.output, "1.7.0", &["--prune"])?;
    assert!(output.status.success(), "{}", stderr(&output));
    let mut left: Vec<String> = fs::read_dir(&fixture.output)?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_>>()?;
    left.sort();
    assert_eq!(
        left,
        [
            "com.example.bar-v1.0.0.ito",
            "com.example.foo-v1.1.0.ito",
            "notes.txt"
        ]
    );
    Ok(())
}

#[test]
fn a_failing_old_build_names_the_version_and_commit_and_cleans_up() -> Result<()> {
    let fixture = fixture("compile_error!(\"old site layout\");\n")?;
    let [_, _, foo_1_1_again, _] = &fixture.foo;
    let output = run(&fixture.repo, &fixture.output, "1.7.0", &[])?;
    assert!(!output.status.success());
    let message = stderr(&output);
    for needle in ["com.example.foo", "1.1.0", "oldest_working_version"] {
        assert!(message.contains(needle), "{needle} missing from {message}");
    }
    // The last commit of 1.1.0 is the one that failed.
    assert!(
        message.contains(foo_1_1_again),
        "commit missing from {message}"
    );
    assert_eq!(worktrees(&fixture.repo)?, 1, "the worktree is removed");
    assert!(!fixture.output.join("com.example.foo-v1.1.0.ito").exists());
    Ok(())
}
