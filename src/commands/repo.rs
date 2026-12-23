use crate::models::{PluginManifest, RepoIndex, RepoPackage, RepoVersion, Version};
use crate::wasm::require_min_app_version;
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// The manifest of an `.ito` file, or None if it can't be read; callers warn about those.
pub fn read_manifest(path: &Path) -> Option<PluginManifest> {
    let mut archive = zip::ZipArchive::new(File::open(path).ok()?).ok()?;
    let mut manifest_file = archive.by_name("manifest.json").ok()?;
    let mut content = String::new();
    manifest_file.read_to_string(&mut content).ok()?;
    serde_json::from_str(&content).ok()
}

/// An `.ito` file read for the index.
#[derive(Debug)]
struct Package {
    path: PathBuf,
    manifest: PluginManifest,
    sha256: String,
}

impl Package {
    fn file_name(&self) -> String {
        format!("{}-v{}.ito", self.manifest.id, self.manifest.version)
    }

    fn repo_version(&self) -> RepoVersion {
        let manifest = &self.manifest;
        RepoVersion {
            version: manifest.version.clone(),
            min_app_version: manifest.min_app_version.clone(),
            download_url: format!("packages/{}", self.file_name()),
            sha256: self.sha256.clone(),
            abi: manifest.abi,
            sdk: manifest.sdk.clone(),
            imports: manifest.imports.clone(),
            kinds: manifest.kinds.clone(),
            features: manifest.features.clone(),
        }
    }
}

/// Reads every `.ito` file in `input`, in file name order. Files that aren't packages are
/// skipped with a warning.
fn load_packages(input: &Path) -> Result<Vec<Package>> {
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(input).context("Failed to read input directory")? {
        let path = entry.context("Failed to read directory entry")?.path();
        if path.extension().is_some_and(|ext| ext == "ito") {
            paths.push(path);
        }
    }
    paths.sort();

    let mut packages = Vec::new();
    for path in paths {
        tracing::info!("Processing {:?}", path);
        let buffer = std::fs::read(&path).context("Failed to read .ito file")?;
        let sha256 = hex::encode(Sha256::digest(&buffer));
        let mut archive = match zip::ZipArchive::new(std::io::Cursor::new(buffer)) {
            Ok(archive) => archive,
            Err(_) => {
                tracing::warn!("Could not read {:?} as ZIP.", path);
                continue;
            }
        };
        let mut manifest_file = match archive.by_name("manifest.json") {
            Ok(file) => file,
            Err(_) => {
                tracing::warn!("manifest.json not found in {:?}", path);
                continue;
            }
        };
        let mut content = String::new();
        manifest_file
            .read_to_string(&mut content)
            .context("Failed to read manifest.json")?;
        match serde_json::from_str(&content) {
            Ok(manifest) => packages.push(Package {
                path,
                manifest,
                sha256,
            }),
            Err(error) => tracing::warn!("Invalid manifest in {:?}: {}", path, error),
        }
    }
    Ok(packages)
}

/// Fails if any package has a manifest without an `abi`, or one that needs Ito 1.9 (it imports
/// the clock or lists features) while allowing an older app to install it.
fn require_publishable(packages: &[Package]) -> Result<()> {
    for Package { path, manifest, .. } in packages {
        if manifest.abi.is_none() {
            bail!("{path:?} has a manifest without an abi; build it with `ito-pkg pack`");
        }
        let features: Vec<&str> = manifest
            .features
            .iter()
            .flatten()
            .map(String::as_str)
            .collect();
        require_min_app_version(
            &manifest.min_app_version,
            manifest.imports.as_deref().unwrap_or_default(),
            &features,
        )
        .with_context(|| format!("{path:?} can't be published"))?;
        manifest
            .check_oldest_working_version()
            .with_context(|| format!("{path:?} can't be published"))?;
    }
    Ok(())
}

/// The versions of one plugin id that the index serves.
#[derive(Debug)]
struct Served {
    /// Newest first. Never empty.
    packages: Vec<Package>,
    /// The index in `packages` that apps predating `versions` install.
    legacy: usize,
}

/// A package paired with its parsed version, for sorting.
struct Numbered {
    version: Version,
    package: Package,
}

fn parse_version(text: &str, package: &Package) -> Result<Version> {
    text.parse().with_context(|| {
        format!(
            "{:?}: version {}, so it can't be compared with the other versions of {}",
            package.path, text, package.manifest.id
        )
    })
}

/// Groups packages by id, in id order, and chooses which versions to serve.
///
/// An id with several packages is sorted newest first; two with the same version are refused, and
/// any older than the newest one's `oldest_working_version` are dropped. Versions are parsed only
/// when something needs them compared: several packages for an id, or `legacy_app_version`.
fn plan_served(
    packages: Vec<Package>,
    legacy_app_version: Option<&Version>,
) -> Result<Vec<Served>> {
    let mut by_id: BTreeMap<String, Vec<Package>> = BTreeMap::new();
    for package in packages {
        by_id
            .entry(package.manifest.id.clone())
            .or_default()
            .push(package);
    }

    let mut served = Vec::new();
    for (id, group) in by_id {
        if group.len() == 1 && legacy_app_version.is_none() {
            served.push(Served {
                packages: group,
                legacy: 0,
            });
            continue;
        }

        let mut numbered = group
            .into_iter()
            .map(|package| {
                Ok(Numbered {
                    version: parse_version(&package.manifest.version, &package)?,
                    package,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        numbered.sort_by(|a, b| b.version.cmp(&a.version));
        for pair in numbered.windows(2) {
            if let [newer, older] = pair
                && newer.version == older.version
            {
                bail!(
                    "{id} {} is in both {:?} and {:?}",
                    older.package.manifest.version,
                    newer.package.path,
                    older.package.path
                );
            }
        }
        if let Some(oldest) = numbered
            .first()
            .and_then(|newest| newest.package.manifest.oldest_working_version.clone())
        {
            numbered.retain(|entry| {
                let keep = entry.version >= oldest;
                if !keep {
                    tracing::info!(
                        "Not serving {id} {}: the newest version says the oldest working one is {oldest}",
                        entry.package.manifest.version
                    );
                }
                keep
            });
        }

        let mut legacy = 0;
        if let Some(app) = legacy_app_version
            && numbered.len() > 1
        {
            let mut lowest: Option<Version> = None;
            for (index, entry) in numbered.iter().enumerate() {
                let minimum: Version = entry
                    .package
                    .manifest
                    .min_app_version
                    .parse()
                    .with_context(|| format!("{:?}: min_app_version", entry.package.path))?;
                if lowest.as_ref().is_some_and(|lowest| minimum >= *lowest) {
                    continue;
                }
                // When none runs on `app`, this ends on the version the most older apps can run.
                legacy = index;
                if minimum <= *app {
                    break;
                }
                lowest = Some(minimum);
            }
        }
        served.push(Served {
            packages: numbered.into_iter().map(|entry| entry.package).collect(),
            legacy,
        });
    }
    Ok(served)
}

pub fn build_repo(
    input: PathBuf,
    output: PathBuf,
    name: &str,
    url: &str,
    description: &str,
    legacy_app_version: Option<&Version>,
) -> Result<()> {
    // Refuse before writing anything, so a refusal leaves no partial repository.
    let packages = load_packages(&input)?;
    require_publishable(&packages)?;
    let served = plan_served(packages, legacy_app_version)?;

    if !output.exists() {
        std::fs::create_dir_all(&output).context("Failed to create output directory")?;
    }

    let packages_dir = output.join("packages");
    let icons_dir = output.join("icons");
    std::fs::create_dir_all(&packages_dir).context("Failed to create packages directory")?;
    std::fs::create_dir_all(&icons_dir).context("Failed to create icons directory")?;

    let mut repo_packages = Vec::new();
    for Served { packages, legacy } in served {
        for package in &packages {
            std::fs::copy(&package.path, packages_dir.join(package.file_name()))
                .context("Failed to copy .ito file")?;
        }
        let (Some(newest), Some(installed)) = (packages.first(), packages.get(legacy)) else {
            continue;
        };

        let mut icon_url = None;
        let file = File::open(&newest.path).context("Failed to reopen .ito file for ZIP")?;
        let mut archive = zip::ZipArchive::new(file).context("Failed to reopen .ito file")?;
        if let Ok(mut icon_file) = archive.by_name("icon.png") {
            let icon_filename = format!("{}-v{}.png", newest.manifest.id, newest.manifest.version);
            let mut out_icon = File::create(icons_dir.join(&icon_filename))
                .context("Failed to create icon file")?;
            std::io::copy(&mut icon_file, &mut out_icon).context("Failed to copy icon content")?;
            icon_url = Some(format!("icons/{icon_filename}"));
        }

        let manifest = &newest.manifest;
        let installed = installed.repo_version();
        repo_packages.push(RepoPackage {
            id: manifest.id.clone(),
            name: manifest.name.clone(),
            version: installed.version,
            min_app_version: installed.min_app_version,
            download_url: installed.download_url,
            icon_url,
            sha256: installed.sha256,
            plugin_type: manifest.plugin_type.clone(),
            kinds: installed.kinds,
            summary: manifest.summary.clone(),
            abi: installed.abi,
            sdk: installed.sdk,
            imports: installed.imports,
            features: installed.features,
            archived: manifest.archived,
            archived_reason: manifest.archived_reason.clone(),
            archived_date: manifest.archived_date.clone(),
            versions: (packages.len() > 1)
                .then(|| packages.iter().map(Package::repo_version).collect()),
        });
    }

    let index = RepoIndex {
        repo_name: name.to_string(),
        repo_url: url.to_string(),
        description: description.to_string(),
        packages: repo_packages,
    };

    let index_path = output.join("index.json");
    let mut index_file = File::create(&index_path).context("Failed to create index.json")?;
    let index_json = serde_json::to_string_pretty(&index).context("Failed to serialize index")?;
    index_file
        .write_all(index_json.as_bytes())
        .context("Failed to write index.json")?;

    let min_index_path = output.join("index.min.json");
    let mut min_index_file =
        File::create(&min_index_path).context("Failed to create index.min.json")?;
    let min_index_json = serde_json::to_string(&index).context("Failed to serialize min index")?;
    min_index_file
        .write_all(min_index_json.as_bytes())
        .context("Failed to write index.min.json")?;

    tracing::info!("Repository built successfully at {:?}", output);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch directory removed on drop, unique per test and process.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Result<Self> {
            let dir = std::env::temp_dir().join(format!("ito-pkg-{}-{name}", std::process::id()));
            if dir.exists() {
                std::fs::remove_dir_all(&dir)?;
            }
            std::fs::create_dir_all(&dir)?;
            Ok(Self(dir))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Writes `<dir>/<file>.ito` holding only the manifest, which is all `repo` reads besides the
    /// icon.
    fn write_package(dir: &Path, file: &str, manifest: &serde_json::Value) -> Result<()> {
        let mut zip = zip::ZipWriter::new(File::create(dir.join(format!("{file}.ito")))?);
        zip.start_file("manifest.json", zip::write::SimpleFileOptions::default())?;
        zip.write_all(manifest.to_string().as_bytes())?;
        zip.finish()?;
        Ok(())
    }

    fn manifest(id: &str, abi: Option<u32>) -> serde_json::Value {
        let mut manifest = serde_json::json!({
            "id": id, "name": "P", "version": "1.0.0", "min_app_version": "1.5.0",
            "type": "manga", "kinds": ["manga"], "imports": []
        });
        if let (Some(abi), Some(fields)) = (abi, manifest.as_object_mut()) {
            fields.insert("abi".to_string(), abi.into());
        }
        manifest
    }

    #[test]
    fn a_package_without_an_abi_is_refused_and_not_published() -> Result<()> {
        let scratch = Scratch::new("repo-no-abi")?;
        let (input, output) = (scratch.0.join("in"), scratch.0.join("out"));
        std::fs::create_dir_all(&input)?;
        write_package(&input, "p", &manifest("p", None))?;

        let error = build_repo(
            input,
            output.clone(),
            "R",
            "https://example.test",
            "d",
            None,
        )
        .err()
        .map(|error| error.to_string());

        assert!(
            error.is_some_and(|message| message.contains("abi")),
            "expected a refusal naming the missing abi"
        );
        assert!(!output.exists());
        Ok(())
    }

    #[test]
    fn one_package_without_an_abi_leaves_nothing_written_for_the_others() -> Result<()> {
        let scratch = Scratch::new("repo-mixed")?;
        let (input, output) = (scratch.0.join("in"), scratch.0.join("out"));
        std::fs::create_dir_all(&input)?;
        write_package(&input, "a", &manifest("a", Some(3)))?;
        write_package(&input, "b", &manifest("b", None))?;

        assert!(
            build_repo(
                input,
                output.clone(),
                "R",
                "https://example.test",
                "d",
                None
            )
            .is_err()
        );

        // Whichever order the directory lists them in, the valid package is not copied either.
        assert!(!output.exists());
        Ok(())
    }

    #[test]
    fn a_package_with_an_abi_is_indexed_with_it() -> Result<()> {
        let scratch = Scratch::new("repo-abi")?;
        let (input, output) = (scratch.0.join("in"), scratch.0.join("out"));
        std::fs::create_dir_all(&input)?;
        write_package(&input, "p", &manifest("p", Some(3)))?;

        build_repo(
            input,
            output.clone(),
            "R",
            "https://example.test",
            "d",
            None,
        )?;

        let index: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(output.join("index.json"))?)?;
        assert_eq!(index["packages"][0]["abi"], 3);
        Ok(())
    }

    #[test]
    fn a_packages_summary_is_indexed_and_an_absent_one_is_not() -> Result<()> {
        let scratch = Scratch::new("repo-summary")?;
        let (input, output) = (scratch.0.join("in"), scratch.0.join("out"));
        std::fs::create_dir_all(&input)?;
        let mut summarized = manifest("a", Some(3));
        summarized["summary"] = "Comics and manga server".into();
        write_package(&input, "a", &summarized)?;
        write_package(&input, "b", &manifest("b", Some(3)))?;

        build_repo(
            input,
            output.clone(),
            "R",
            "https://example.test",
            "d",
            None,
        )?;

        let index: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(output.join("index.min.json"))?)?;
        for package in index["packages"].as_array().into_iter().flatten() {
            match package["id"].as_str() {
                Some("a") => assert_eq!(package["summary"], "Comics and manga server"),
                Some("b") => assert!(package.get("summary").is_none()),
                other => panic!("unexpected package {other:?}"),
            }
        }
        assert_eq!(index["packages"].as_array().map(Vec::len), Some(2));
        Ok(())
    }

    #[test]
    fn a_packages_features_are_indexed_and_absent_ones_are_not() -> Result<()> {
        let scratch = Scratch::new("repo-features")?;
        let (input, output) = (scratch.0.join("in"), scratch.0.join("out"));
        std::fs::create_dir_all(&input)?;
        let mut featured = manifest("a", Some(3));
        featured["min_app_version"] = "1.9.0".into();
        featured["imports"] = serde_json::json!(["ito:core/clock.now_v1"]);
        featured["features"] = serde_json::json!(["sync_push", "pages"]);
        write_package(&input, "a", &featured)?;
        write_package(&input, "b", &manifest("b", Some(3)))?;

        build_repo(
            input,
            output.clone(),
            "R",
            "https://example.test",
            "d",
            None,
        )?;

        let index: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(output.join("index.json"))?)?;
        for package in index["packages"].as_array().into_iter().flatten() {
            match package["id"].as_str() {
                Some("a") => assert_eq!(
                    package["features"],
                    serde_json::json!(["sync_push", "pages"])
                ),
                Some("b") => assert!(package.get("features").is_none()),
                other => panic!("unexpected package {other:?}"),
            }
        }
        assert_eq!(index["packages"].as_array().map(Vec::len), Some(2));
        Ok(())
    }

    #[test]
    fn a_package_needing_ito_1_9_with_an_older_minimum_is_refused_and_not_published() -> Result<()>
    {
        let scratch = Scratch::new("repo-min-version")?;
        let (input, output) = (scratch.0.join("in"), scratch.0.join("out"));
        std::fs::create_dir_all(&input)?;
        write_package(&input, "ok", &manifest("ok", Some(3)))?;
        let mut clock = manifest("clock", Some(3));
        clock["imports"] = serde_json::json!(["ito:core/clock.now_v1"]);
        write_package(&input, "clock", &clock)?;

        let error = build_repo(
            input.clone(),
            output.clone(),
            "R",
            "https://example.test",
            "d",
            None,
        )
        .err()
        .map(|error| format!("{error:#}"));
        assert!(
            error.is_some_and(|message| message.contains("at least 1.9.0")),
            "expected a refusal naming the minimum version"
        );
        assert!(!output.exists());

        std::fs::remove_file(input.join("clock.ito"))?;
        let mut featured = manifest("featured", Some(3));
        featured["features"] = serde_json::json!(["actions"]);
        write_package(&input, "featured", &featured)?;
        assert!(
            build_repo(
                input,
                output.clone(),
                "R",
                "https://example.test",
                "d",
                None
            )
            .is_err()
        );
        assert!(!output.exists());
        Ok(())
    }

    fn versioned(id: &str, version: &str, min_app_version: &str) -> serde_json::Value {
        let mut manifest = manifest(id, Some(3));
        manifest["version"] = version.into();
        manifest["min_app_version"] = min_app_version.into();
        manifest["name"] = format!("{id} {version}").into();
        manifest
    }

    /// Builds a repository from `(file name, manifest)` pairs and returns the index and the
    /// output directory, or the error.
    fn repo_of(
        scratch: &Scratch,
        packages: &[(&str, serde_json::Value)],
        legacy: Option<&str>,
    ) -> Result<(serde_json::Value, PathBuf)> {
        let (input, output) = (scratch.0.join("in"), scratch.0.join("out"));
        std::fs::create_dir_all(&input)?;
        for (file, manifest) in packages {
            write_package(&input, file, manifest)?;
        }
        let legacy = legacy.map(str::parse::<Version>).transpose()?;
        build_repo(
            input,
            output.clone(),
            "R",
            "https://example.test",
            "d",
            legacy.as_ref(),
        )?;
        let index = serde_json::from_str(&std::fs::read_to_string(output.join("index.json"))?)?;
        Ok((index, output))
    }

    fn version_list(package: &serde_json::Value) -> Vec<&str> {
        package["versions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| entry["version"].as_str())
            .collect()
    }

    #[test]
    fn several_versions_of_one_id_become_one_package_newest_first() -> Result<()> {
        let scratch = Scratch::new("repo-versions")?;
        let mut newest = versioned("p", "2.10.0", "1.13.0");
        newest["summary"] = "Newest summary".into();
        let mut oldest = versioned("p", "1.0.0", "1.0.0");
        oldest["summary"] = "Old summary".into();
        oldest["abi"] = 2.into();
        let (index, output) = repo_of(
            &scratch,
            &[
                ("a", versioned("p", "2.9.0", "1.5.0")),
                ("b", newest),
                ("c", oldest),
                ("other", versioned("o", "1.0.0", "1.5.0")),
            ],
            None,
        )?;

        let packages = index["packages"].as_array().into_iter().flatten();
        let ids: Vec<_> = packages.clone().filter_map(|p| p["id"].as_str()).collect();
        assert_eq!(ids, ["o", "p"], "packages are sorted by id");
        let p = &index["packages"][1];
        // 2.10.0 is above 2.9.0.
        assert_eq!(version_list(p), ["2.10.0", "2.9.0", "1.0.0"]);
        assert_eq!(p["version"], "2.10.0");
        assert_eq!(p["min_app_version"], "1.13.0");
        assert_eq!(p["download_url"], "packages/p-v2.10.0.ito");
        assert_eq!(p["name"], "p 2.10.0");
        assert_eq!(p["summary"], "Newest summary");
        assert_eq!(p["versions"][2]["abi"], 2);
        assert_eq!(p["versions"][2]["download_url"], "packages/p-v1.0.0.ito");
        assert_eq!(p["versions"][0]["sha256"], p["sha256"]);
        assert!(p["versions"][0].get("name").is_none());
        assert!(p["versions"][0].get("summary").is_none());
        // A package with one version has no list.
        assert!(index["packages"][0].get("versions").is_none());
        for file in ["p-v2.10.0", "p-v2.9.0", "p-v1.0.0", "o-v1.0.0"] {
            assert!(output.join("packages").join(format!("{file}.ito")).exists());
        }
        Ok(())
    }

    #[test]
    fn legacy_apps_get_the_newest_version_they_can_run() -> Result<()> {
        let packages = [
            ("a", versioned("p", "3.0.0", "1.13.0")),
            ("b", versioned("p", "2.0.0", "1.8.0")),
            ("c", versioned("p", "1.0.0", "1.5.0")),
        ];
        for (legacy, installed) in [
            (None, "3.0.0"),
            (Some("1.13.0"), "3.0.0"),
            (Some("1.12.9"), "2.0.0"),
            (Some("1.8.0"), "2.0.0"),
            (Some("1.7.0"), "1.0.0"),
            // Nothing runs on this app; 1.0.0 is the one most other old apps can run.
            (Some("1.0.0"), "1.0.0"),
        ] {
            let scratch = Scratch::new(&format!("repo-legacy-{}", legacy.unwrap_or("none")))?;
            let (index, _) = repo_of(&scratch, &packages, legacy)?;
            let p = &index["packages"][0];
            assert_eq!(p["version"], installed, "legacy {legacy:?}");
            assert_eq!(
                p["name"], "p 3.0.0",
                "the name always comes from the newest"
            );
            assert_eq!(version_list(p), ["3.0.0", "2.0.0", "1.0.0"]);
            let entry = &p["versions"][version_list(p)
                .iter()
                .position(|v| *v == installed)
                .unwrap_or(0)];
            assert_eq!(
                p["download_url"], entry["download_url"],
                "legacy {legacy:?}"
            );
            assert_eq!(
                p["min_app_version"], entry["min_app_version"],
                "legacy {legacy:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn the_legacy_flag_on_a_single_version_changes_nothing() -> Result<()> {
        let scratch = Scratch::new("repo-legacy-single")?;
        let (index, _) = repo_of(
            &scratch,
            &[("a", versioned("p", "3.0.0", "1.13.0"))],
            Some("1.0.0"),
        )?;
        assert_eq!(index["packages"][0]["version"], "3.0.0");
        assert!(index["packages"][0].get("versions").is_none());
        Ok(())
    }

    #[test]
    fn the_same_version_twice_is_refused_naming_both_files_and_writes_nothing() -> Result<()> {
        let scratch = Scratch::new("repo-duplicate")?;
        let (input, output) = (scratch.0.join("in"), scratch.0.join("out"));
        std::fs::create_dir_all(&input)?;
        write_package(&input, "first", &versioned("p", "1.2.0", "1.5.0"))?;
        write_package(&input, "second", &versioned("p", "1.2", "1.5.0"))?;
        write_package(&input, "unrelated", &versioned("q", "1.0.0", "1.5.0"))?;

        let error = build_repo(
            input,
            output.clone(),
            "R",
            "https://example.test",
            "d",
            None,
        )
        .err()
        .map(|error| format!("{error:#}"))
        .unwrap_or_default();

        assert!(
            error.contains("first.ito") && error.contains("second.ito"),
            "{error}"
        );
        assert!(!output.exists());
        Ok(())
    }

    #[test]
    fn oldest_working_version_drops_older_versions_and_stays_out_of_the_index() -> Result<()> {
        let scratch = Scratch::new("repo-oldest-working")?;
        let mut newest = versioned("p", "2.5.0", "1.13.0");
        newest["oldest_working_version"] = "2.4.4".into();
        let (index, output) = repo_of(
            &scratch,
            &[
                ("a", newest),
                ("b", versioned("p", "2.4.4", "1.8.0")),
                ("c", versioned("p", "2.4.3", "1.5.0")),
                ("d", versioned("p", "2.0.0", "1.0.0")),
            ],
            Some("1.0.0"),
        )?;

        let p = &index["packages"][0];
        assert_eq!(version_list(p), ["2.5.0", "2.4.4"]);
        // Both remaining versions need more than 1.0.0; 2.4.4 runs on more old apps.
        assert_eq!(p["version"], "2.4.4");
        assert!(!output.join("packages/p-v2.4.3.ito").exists());
        assert!(!output.join("packages/p-v2.0.0.ito").exists());
        let text = std::fs::read_to_string(output.join("index.json"))?;
        assert!(!text.contains("oldest_working_version"), "{text}");
        Ok(())
    }

    #[test]
    fn oldest_working_version_on_an_older_package_does_not_drop_the_newer() -> Result<()> {
        let scratch = Scratch::new("repo-oldest-working-older")?;
        let mut older = versioned("p", "1.0.0", "1.0.0");
        older["oldest_working_version"] = "1.0.0".into();
        let (index, _) = repo_of(
            &scratch,
            &[("a", older), ("b", versioned("p", "2.0.0", "1.5.0"))],
            None,
        )?;
        assert_eq!(version_list(&index["packages"][0]), ["2.0.0", "1.0.0"]);
        Ok(())
    }

    #[test]
    fn an_oldest_working_version_above_the_version_is_refused() -> Result<()> {
        let scratch = Scratch::new("repo-oldest-working-above")?;
        let mut package = versioned("p", "2.0.0", "1.5.0");
        package["oldest_working_version"] = "2.0.1".into();
        let result = repo_of(&scratch, &[("a", package)], None);
        assert!(result.is_err());
        assert!(!scratch.0.join("out").exists());
        Ok(())
    }

    #[test]
    fn a_malformed_version_matters_only_where_versions_are_compared() -> Result<()> {
        // One package for the id and no legacy flag: nothing is compared.
        let scratch = Scratch::new("repo-malformed-alone")?;
        let (index, _) = repo_of(
            &scratch,
            &[("a", versioned("p", "2.0-beta", "1.5.0"))],
            None,
        )?;
        assert_eq!(index["packages"][0]["version"], "2.0-beta");

        let scratch = Scratch::new("repo-malformed-several")?;
        let error = repo_of(
            &scratch,
            &[
                ("a", versioned("p", "2.0-beta", "1.5.0")),
                ("b", versioned("p", "1.0.0", "1.5.0")),
            ],
            None,
        )
        .err()
        .map(|error| format!("{error:#}"))
        .unwrap_or_default();
        assert!(
            error.contains("a.ito") && error.contains("2.0-beta"),
            "{error}"
        );
        assert!(!scratch.0.join("out").exists());

        let scratch = Scratch::new("repo-malformed-flag")?;
        assert!(
            repo_of(
                &scratch,
                &[("a", versioned("p", "2.0-beta", "1.5.0"))],
                Some("1.7.0")
            )
            .is_err()
        );
        Ok(())
    }
}
