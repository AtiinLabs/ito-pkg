use crate::models::{CargoLock, CargoToml, PluginManifest};
use crate::wasm::{WasmInterface, require_min_app_version};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use zip::write::SimpleFileOptions;

/// Where `pack` writes, when not the defaults.
#[derive(Debug, Default)]
pub struct PackDestination<'a> {
    /// The `.ito` file to write. Defaults to `<crate name>.ito` in the plugin directory.
    pub package: Option<&'a Path>,
    /// Cargo's target directory for the build. Defaults to Cargo's own choice.
    pub cargo_target_dir: Option<&'a Path>,
}

pub fn pack_plugin(plugin_dir: PathBuf, expected_abi: Option<u32>) -> Result<()> {
    pack_plugin_to(&plugin_dir, expected_abi, &PackDestination::default())?;
    Ok(())
}

/// Builds and packages the plugin in `plugin_dir`, returning the path of the `.ito` file.
pub fn pack_plugin_to(
    plugin_dir: &Path,
    expected_abi: Option<u32>,
    destination: &PackDestination<'_>,
) -> Result<PathBuf> {
    let plugin_dir = plugin_dir
        .canonicalize()
        .context("Failed to canonicalize plugin directory path")?;

    let cargo_toml_path = plugin_dir.join("Cargo.toml");
    if !cargo_toml_path.exists() {
        bail!("Cargo.toml not found in directory {:?}", plugin_dir);
    }

    let cargo_toml_content =
        std::fs::read_to_string(&cargo_toml_path).context("Failed to read Cargo.toml")?;
    let cargo_toml: CargoToml =
        toml::from_str(&cargo_toml_content).context("Failed to parse Cargo.toml")?;

    let plugin_name = cargo_toml.package.name;
    tracing::info!("Found plugin: {}", plugin_name);

    tracing::info!("Building plugin...");
    let wasm_file = build_wasm(
        &plugin_dir,
        &cargo_toml_path,
        &plugin_name,
        destination.cargo_target_dir,
    )?;

    // Look for manifest.json
    let mut manifest_file = plugin_dir.join("manifest.json");
    if !manifest_file.exists() {
        // Fallback to old name
        manifest_file = plugin_dir.join(format!("{}.json", plugin_name));
        if !manifest_file.exists() {
            bail!("manifest.json not found in plugin root.");
        }
    }

    // Validate manifest
    let manifest_content =
        std::fs::read_to_string(&manifest_file).context("Failed to read manifest.json")?;
    let mut manifest = serde_json::from_str::<PluginManifest>(&manifest_content)
        .context("Invalid manifest.json format")?;
    manifest.check_oldest_working_version()?;

    // The archive date is recorded in the package now but written back to the source manifest
    // only once the module has passed inspection, so a refused pack leaves the source untouched.
    let mut archived_writeback = None;
    if manifest.archived.unwrap_or(false) && manifest.archived_date.is_none() {
        manifest.archived_date = Some(chrono::Utc::now().format("%Y-%m-%d").to_string());
        archived_writeback = Some(
            serde_json::to_string_pretty(&manifest)
                .context("Failed to serialize updated manifest")?,
        );
    }

    // What the module needs from the host is read from the module itself, so the manifest and
    // repository index can't disagree with it.
    let mut wasm_content = Vec::new();
    File::open(&wasm_file)
        .with_context(|| format!("Failed to open Cargo artifact {}", wasm_file.display()))?
        .read_to_end(&mut wasm_content)
        .context("Failed to read wasm content")?;
    let interface = WasmInterface::inspect(&wasm_content, expected_abi)
        .with_context(|| format!("Refusing to package {}", wasm_file.display()))?;
    manifest.abi = Some(interface.abi());
    if let Some(kinds) = interface.kinds()? {
        manifest.set_kinds(&kinds);
    } else if !crate::wasm::KINDS.contains(&manifest.plugin_type.as_str()) {
        bail!(
            "Manifest type \"{}\" must be one of {:?}",
            manifest.plugin_type,
            crate::wasm::KINDS
        );
    }
    manifest.imports = Some(interface.import_names());
    let features = interface.features()?;
    manifest.features = (!features.is_empty())
        .then(|| features.iter().map(|feature| feature.to_string()).collect());
    require_min_app_version(
        &manifest.min_app_version,
        &interface.import_names(),
        &features,
    )
    .with_context(|| format!("Refusing to package {}", wasm_file.display()))?;
    manifest.sdk = sdk_version(&plugin_dir, &plugin_name)?;

    let final_manifest_content =
        serde_json::to_string(&manifest).context("Failed to serialize manifest")?;

    if let Some(content) = archived_writeback {
        std::fs::write(&manifest_file, content)
            .context("Failed to write updated manifest.json back")?;
    }

    let output_file = match destination.package {
        Some(package) => package.to_path_buf(),
        None => plugin_dir.join(format!("{}.ito", plugin_name)),
    };
    tracing::info!("Creating package: {:?}", output_file);

    let file = File::create(&output_file).context("Failed to create output file")?;
    let mut zip = zip::ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

    zip.start_file("main.wasm", options)
        .context("Failed to start main.wasm in zip")?;
    zip.write_all(&wasm_content)
        .context("Failed to write wasm content to zip")?;

    zip.start_file("manifest.json", options)
        .context("Failed to start manifest.json in zip")?;
    zip.write_all(final_manifest_content.as_bytes())
        .context("Failed to write manifest content to zip")?;

    let icon_file = plugin_dir.join("icon.png");
    if icon_file.exists() {
        zip.start_file("icon.png", options)
            .context("Failed to start icon.png in zip")?;
        let mut icon_content = Vec::new();
        File::open(&icon_file)
            .context("Failed to open icon.png")?
            .read_to_end(&mut icon_content)
            .context("Failed to read icon content")?;
        zip.write_all(&icon_content)
            .context("Failed to write icon content to zip")?;
    }

    zip.finish().context("Failed to finish zip file")?;

    tracing::info!(
        "Successfully packaged plugin into {}!",
        output_file.display()
    );
    Ok(output_file)
}

#[derive(Deserialize)]
#[serde(tag = "reason", rename_all = "kebab-case")]
enum CargoMessage {
    CompilerArtifact {
        manifest_path: PathBuf,
        target: CargoTarget,
        filenames: Vec<PathBuf>,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct CargoTarget {
    crate_types: Vec<String>,
}

fn build_wasm(
    plugin_dir: &Path,
    manifest_path: &Path,
    plugin_name: &str,
    cargo_target_dir: Option<&Path>,
) -> Result<PathBuf> {
    let selected_manifest = manifest_path
        .canonicalize()
        .context("Failed to resolve the plugin Cargo.toml")?;
    let mut command = Command::new("cargo");
    if let Some(target_dir) = cargo_target_dir {
        command.env("CARGO_TARGET_DIR", target_dir);
    }
    let mut cargo = command
        .args([
            "build",
            "--locked",
            "--lib",
            "--release",
            "--target",
            "wasm32-unknown-unknown",
            "--message-format=json-render-diagnostics",
        ])
        .arg("--manifest-path")
        .arg(manifest_path)
        .args(["--package", plugin_name])
        .current_dir(plugin_dir)
        .stdout(Stdio::piped())
        .spawn()
        .context("Failed to run cargo build")?;
    let stdout = cargo.stdout.take().context("Missing Cargo build output")?;
    let artifact = cargo_wasm_artifact(BufReader::new(stdout), &selected_manifest);
    let status = cargo.wait().context("Failed to wait for cargo build")?;
    if !status.success() {
        bail!("Cargo build failed with status {status}");
    }
    artifact
}

fn cargo_wasm_artifact(mut output: impl BufRead, selected_manifest: &Path) -> Result<PathBuf> {
    let mut line = String::new();
    let mut artifact = None;
    let mut ambiguous = false;
    loop {
        line.clear();
        if output
            .read_line(&mut line)
            .context("Failed to read Cargo build output")?
            == 0
        {
            break;
        }
        let Ok(CargoMessage::CompilerArtifact {
            manifest_path,
            target,
            filenames,
        }) = serde_json::from_str(&line)
        else {
            // Cargo can interleave output from tools that do not write JSON.
            continue;
        };
        if !target.crate_types.iter().any(|kind| kind == "cdylib")
            || (manifest_path != selected_manifest
                && !manifest_path
                    .canonicalize()
                    .is_ok_and(|path| path == selected_manifest))
        {
            continue;
        }
        // Fresh build messages still identify the artifact from this invocation.
        for filename in filenames.into_iter().filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "wasm")
        }) {
            if let Some(selected) = &artifact {
                ambiguous |= selected != &filename;
            } else {
                artifact = Some(filename);
            }
        }
    }
    if ambiguous {
        bail!(
            "Cargo reported multiple Wasm artifacts for {}",
            selected_manifest.display()
        );
    }
    artifact.with_context(|| {
        format!(
            "Cargo did not report a cdylib Wasm artifact for {}",
            selected_manifest.display()
        )
    })
}

/// The ito-rs version the plugin was built with, from the nearest Cargo.lock: "ito-rs 0.1.0" for a
/// registry release, "ito-rs 0.1.0 (39749ae)" for a git dependency, "ito-rs 0.1.0 (path)" for a
/// local checkout. The plugin's own dependency entry picks the ito-rs when the lock has several.
/// None when there's no lock or no ito-rs.
fn sdk_version(plugin_dir: &Path, plugin_name: &str) -> Result<Option<String>> {
    let Some(lock_path) = plugin_dir
        .ancestors()
        .map(|dir| dir.join("Cargo.lock"))
        .find(|path| path.exists())
    else {
        return Ok(None);
    };
    let lock_content = std::fs::read_to_string(&lock_path).context("Failed to read Cargo.lock")?;
    let lock: CargoLock = toml::from_str(&lock_content).context("Failed to parse Cargo.lock")?;

    // A dependency entry is "ito-rs", "ito-rs 0.1.0" or "ito-rs 0.1.0 (source)", as specific as
    // the lock needs it to be to tell several apart.
    let dependency = lock
        .package
        .iter()
        .find(|package| package.name == plugin_name)
        .and_then(|plugin| {
            plugin
                .dependencies
                .iter()
                .find(|entry| entry.split(' ').next() == Some("ito-rs"))
        });
    let mut wanted = dependency
        .map(|entry| entry.splitn(3, ' ').skip(1))
        .into_iter()
        .flatten();
    let wanted_version = wanted.next();
    let wanted_source = wanted
        .next()
        .map(|source| source.trim_matches(|c| c == '(' || c == ')'));

    Ok(lock
        .package
        .iter()
        .filter(|package| package.name == "ito-rs")
        .find(|package| {
            wanted_version.is_none_or(|version| version == package.version)
                && wanted_source.is_none_or(|source| package.source.as_deref() == Some(source))
        })
        .map(|package| {
            let origin = match package.source.as_deref() {
                None => "path".to_string(),
                Some(source) => match source.split_once('#') {
                    Some((_, revision)) => revision.chars().take(7).collect(),
                    None => return format!("ito-rs {}", package.version),
                },
            };
            format!("ito-rs {} ({origin})", package.version)
        }))
}
