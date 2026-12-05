use anyhow::{Context, Result};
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
                "ito-pkg-artifact-{}-{sequence}",
                std::process::id()
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error).context("Create artifact test directory"),
            }
        }
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn pack(root: &Path, target_dir: Option<&Path>) -> Result<Output> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ito-pkg"));
    command
        .args(["pack", "--expect-abi", "3", "--path"])
        .arg(root.join("member"))
        .env("CARGO_HOME", root.join("cargo-home"))
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET_DIR");
    if let Some(target_dir) = target_dir {
        command.env("CARGO_TARGET_DIR", target_dir);
    }
    command.output().context("Run ito-pkg pack")
}

fn assert_artifact(root: &Path, target_dir: &Path, custom_target_dir: Option<&Path>) -> Result<()> {
    let output = pack(root, custom_target_dir)?;
    assert!(
        output.status.success(),
        "pack failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut archive = ZipArchive::new(fs::File::open(root.join("member/sample-plugin.ito"))?)?;
    let mut wasm = Vec::new();
    archive.by_name("main.wasm")?.read_to_end(&mut wasm)?;
    // A plugin that implements no 1.9 feature gets the manifest it always did.
    let mut manifest = String::new();
    archive
        .by_name("manifest.json")?
        .read_to_string(&mut manifest)?;
    assert!(!manifest.contains("features"), "{manifest}");
    let artifact = target_dir.join("wasm32-unknown-unknown/release/renamed_plugin.wasm");
    assert_eq!(
        wasm,
        fs::read(artifact)?,
        "package must contain the reported Wasm"
    );
    Ok(())
}

#[test]
fn packs_current_artifact_and_not_a_stale_default_path() -> Result<()> {
    let temp = ScratchDir::new()?;
    let root = &temp.0;
    let member = root.join("member");
    fs::create_dir_all(member.join("src"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"member\"]\nresolver = \"3\"\n",
    )?;
    fs::write(
        root.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"sample-plugin\"\nversion = \"0.1.0\"\n",
    )?;
    let manifest = "[package]\nname = \"sample-plugin\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\nname = \"renamed_plugin\"\ncrate-type = [\"cdylib\", \"rlib\"]\n";
    fs::write(member.join("Cargo.toml"), manifest)?;
    fs::write(
        member.join("manifest.json"),
        r#"{"id":"com.example.sample","name":"Sample","version":"1.0.0","min_app_version":"1.7.0","type":"manga"}"#,
    )?;
    fs::write(
        member.join("src/lib.rs"),
        "#[unsafe(no_mangle)]\npub extern \"C\" fn ito_abi_version() -> i32 { 3 }\n#[unsafe(no_mangle)]\npub extern \"C\" fn ito_supported_kinds() -> i32 { 1 }\n",
    )?;
    let stale_dir = member.join("target/wasm32-unknown-unknown/release");
    fs::create_dir_all(&stale_dir)?;
    fs::write(stale_dir.join("sample_plugin.wasm"), b"stale Wasm")?;

    assert_artifact(root, &root.join("target"), None)?;
    let target_dir = root.join("custom target");
    assert_artifact(root, &target_dir, Some(&target_dir))?;
    let package = member.join("sample-plugin.ito");
    fs::remove_file(&package)?;
    assert_artifact(root, &target_dir, Some(&target_dir))?;
    let prior_package = fs::read(&package)?;

    fs::write(
        member.join("src/lib.rs"),
        "compile_error!(\"fixture compile failure\");\n",
    )?;
    let failed = pack(root, Some(&target_dir))?;
    assert!(
        !failed.status.success(),
        "a failed build must not package old Wasm"
    );
    assert!(String::from_utf8_lossy(&failed.stderr).contains("fixture compile failure"));
    assert_eq!(
        fs::read(&package)?,
        prior_package,
        "failed build must not replace the package"
    );
    Ok(())
}

fn write_clock_plugin(root: &Path, min_app_version: &str) -> Result<PathBuf> {
    let member = root.join("member");
    fs::create_dir_all(member.join("src"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"member\"]\nresolver = \"3\"\n",
    )?;
    fs::write(
        root.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"sample-plugin\"\nversion = \"0.1.0\"\n",
    )?;
    fs::write(
        member.join("Cargo.toml"),
        "[package]\nname = \"sample-plugin\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\ncrate-type = [\"cdylib\"]\n",
    )?;
    fs::write(
        member.join("manifest.json"),
        format!(
            r#"{{"id":"com.example.sample","name":"Sample","version":"1.0.0","min_app_version":"{min_app_version}","type":"manga"}}"#
        ),
    )?;
    fs::write(
        member.join("src/lib.rs"),
        r#"#[link(wasm_import_module = "ito:core/clock")]
unsafe extern "C" {
    fn now_v1() -> i64;
}
#[unsafe(no_mangle)]
pub extern "C" fn tick() -> i64 { unsafe { now_v1() } }
#[unsafe(no_mangle)]
pub extern "C" fn ito_abi_version() -> i32 { 3 }
#[unsafe(no_mangle)]
pub extern "C" fn ito_supported_kinds() -> i32 { 1 }
#[unsafe(no_mangle)]
pub extern "C" fn ito_features() -> i32 { 4 }
"#,
    )?;
    Ok(member)
}

#[test]
fn a_clock_plugin_needs_a_1_9_manifest_and_records_its_features() -> Result<()> {
    let temp = ScratchDir::new()?;
    let root = &temp.0;
    let member = write_clock_plugin(root, "1.8.0")?;

    let refused = pack(root, None)?;
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("at least 1.9.0"), "{stderr}");
    assert!(!member.join("sample-plugin.ito").exists());

    fs::write(
        member.join("manifest.json"),
        r#"{"id":"com.example.sample","name":"Sample","version":"1.0.0","min_app_version":"1.9.0","type":"manga"}"#,
    )?;
    let packed = pack(root, None)?;
    assert!(
        packed.status.success(),
        "pack failed: {}",
        String::from_utf8_lossy(&packed.stderr)
    );
    let mut archive = ZipArchive::new(fs::File::open(member.join("sample-plugin.ito"))?)?;
    let mut manifest = String::new();
    archive
        .by_name("manifest.json")?
        .read_to_string(&mut manifest)?;
    let manifest: serde_json::Value = serde_json::from_str(&manifest)?;
    assert_eq!(manifest["features"], serde_json::json!(["actions"]));
    assert_eq!(
        manifest["imports"],
        serde_json::json!(["ito:core/clock.now_v1"])
    );

    let verified = Command::new(env!("CARGO_BIN_EXE_ito-pkg"))
        .args(["verify", "--expect-abi", "3"])
        .arg(member.join("sample-plugin.ito"))
        .output()?;
    assert!(
        verified.status.success(),
        "verify failed: {}",
        String::from_utf8_lossy(&verified.stderr)
    );
    Ok(())
}
