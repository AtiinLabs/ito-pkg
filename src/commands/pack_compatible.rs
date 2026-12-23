//! `pack-compatible`: builds the older plugin versions that apps below the current one still need.

use crate::commands::pack::{PackDestination, pack_plugin_to};
use crate::commands::repo::read_manifest;
use crate::models::{PluginManifest, Version};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

/// What `pack-compatible` does with the versions it selects.
#[derive(Debug)]
pub enum Mode {
    /// Build them into the output directory, as `<id>-v<version>.ito`. With `prune`, delete every
    /// other package there first, so a reused directory holds only versions still needed.
    Build { output: PathBuf, prune: bool },
    /// Print one line per version and build nothing.
    DryRun,
}

#[derive(Debug)]
pub struct Request {
    /// A directory of plugin directories.
    pub plugins: PathBuf,
    /// The oldest Ito that should still be able to install every plugin.
    pub oldest_app_version: Version,
    pub expected_abi: Option<u32>,
    pub mode: Mode,
}

/// A plugin version found in git history.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Release {
    id: String,
    /// As written in the manifest; it names the output file.
    version_text: String,
    version: Version,
    min_app_version_text: String,
    min_app_version: Version,
    /// The last commit at which this was the manifest's version.
    commit: String,
}

impl Release {
    fn file_name(&self) -> String {
        format!("{}-v{}.ito", self.id, self.version_text)
    }
}

/// The fields of a manifest that history needs. Old manifests may lack or misspell the rest.
#[derive(Deserialize)]
struct HistoricManifest {
    id: String,
    version: String,
    min_app_version: String,
}

impl HistoricManifest {
    fn release(self, commit: &str) -> Option<Release> {
        Some(Release {
            version: self.version.parse().ok()?,
            min_app_version: self.min_app_version.parse().ok()?,
            id: self.id,
            version_text: self.version,
            min_app_version_text: self.min_app_version,
            commit: commit.to_string(),
        })
    }
}

/// The distinct versions in `history` (newest commit first) that are worth considering: those of
/// plugin `id` below `current` and not below `oldest_working`. Each keeps the newest commit that
/// had it. The result is sorted newest version first.
fn older_releases(
    history: Vec<Release>,
    id: &str,
    current: &Version,
    oldest_working: Option<&Version>,
) -> Vec<Release> {
    let mut seen = BTreeSet::new();
    let mut older: Vec<Release> = history
        .into_iter()
        .filter(|release| {
            release.id == id
                && release.version < *current
                && oldest_working.is_none_or(|oldest| release.version >= *oldest)
        })
        .filter(|release| seen.insert(release.version.clone()))
        .collect();
    older.sort_by(|a, b| b.version.cmp(&a.version));
    older
}

/// The versions some supported app needs. Going from the current version (whose minimum Ito is
/// `current_minimum`) down, a version is needed when it runs on an older Ito than every newer
/// one, and the walk stops once the versions kept so far reach `oldest_app_version`.
/// `older` is sorted newest first.
fn select_needed(
    current_minimum: &Version,
    older: Vec<Release>,
    oldest_app_version: &Version,
) -> Vec<Release> {
    let mut lowest = current_minimum.clone();
    let mut needed = Vec::new();
    for release in older {
        if lowest <= *oldest_app_version {
            break;
        }
        if release.min_app_version < lowest {
            lowest = release.min_app_version.clone();
            needed.push(release);
        }
    }
    needed
}

/// Runs git in `dir` and returns its standard output.
fn git<I, S>(dir: &Path, args: I) -> Result<Vec<u8>>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut command = Command::new("git");
    // Plugin paths are never patterns.
    command
        .env("GIT_LITERAL_PATHSPECS", "1")
        .arg("-C")
        .arg(dir)
        .args(args);
    let output = command.output().context("Failed to run git")?;
    if !output.status.success() {
        bail!(
            "git failed in {}: {}",
            dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

fn git_text<I, S>(dir: &Path, args: I) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let output = git(dir, args)?;
    Ok(String::from_utf8(output)
        .context("git printed text that is not UTF-8")?
        .trim()
        .to_string())
}

/// The manifest versions that first-parent history of HEAD has for the plugin at `rel`, newest
/// commit first. Commits without a readable manifest are skipped.
fn history(top: &Path, rel: &str) -> Result<Vec<Release>> {
    let commits = git_text(
        top,
        ["log", "--first-parent", "--format=%H", "HEAD", "--", rel],
    )?;
    let mut releases = Vec::new();
    for commit in commits.lines() {
        let Ok(content) = git(top, ["show", &format!("{commit}:{rel}/manifest.json")]) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_slice::<HistoricManifest>(&content) else {
            tracing::debug!("Ignoring commit {commit}: unreadable manifest");
            continue;
        };
        match manifest.release(commit) {
            Some(release) => releases.push(release),
            None => tracing::debug!("Ignoring commit {commit}: manifest versions are not numeric"),
        }
    }
    Ok(releases)
}

/// The older versions of one plugin that need building.
#[derive(Debug)]
struct PluginPlan {
    id: String,
    /// The plugin's path inside the repository, with `/` separators.
    rel: String,
    releases: Vec<Release>,
}

fn plan_plugin(top: &Path, dir: &Path, oldest_app_version: &Version) -> Result<PluginPlan> {
    let rel = dir
        .strip_prefix(top)
        .with_context(|| format!("{} is outside {}", dir.display(), top.display()))?
        .components()
        .map(|part| {
            part.as_os_str()
                .to_str()
                .context("Plugin path is not UTF-8")
        })
        .collect::<Result<Vec<_>>>()?
        .join("/");

    let manifest_path = dir.join("manifest.json");
    let manifest: PluginManifest = serde_json::from_str(
        &std::fs::read_to_string(&manifest_path)
            .with_context(|| format!("Failed to read {}", manifest_path.display()))?,
    )
    .with_context(|| format!("Invalid {}", manifest_path.display()))?;
    manifest
        .check_oldest_working_version()
        .with_context(|| format!("Invalid {}", manifest_path.display()))?;
    let current: Version = manifest
        .version
        .parse()
        .with_context(|| format!("{}: version", manifest_path.display()))?;
    let current_minimum: Version = manifest
        .min_app_version
        .parse()
        .with_context(|| format!("{}: min_app_version", manifest_path.display()))?;

    let older = older_releases(
        history(top, &rel)?,
        &manifest.id,
        &current,
        manifest.oldest_working_version.as_ref(),
    );
    Ok(PluginPlan {
        releases: select_needed(&current_minimum, older, oldest_app_version),
        id: manifest.id,
        rel,
    })
}

/// A scratch directory removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("ito-pkg-compatible-{}", std::process::id()));
        if path.exists() {
            std::fs::remove_dir_all(&path).context("Failed to clear the scratch directory")?;
        }
        std::fs::create_dir_all(&path).context("Failed to create the scratch directory")?;
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A detached checkout of one commit, removed on drop even when the build fails.
struct Worktree<'a> {
    top: &'a Path,
    path: PathBuf,
}

impl<'a> Worktree<'a> {
    fn add(top: &'a Path, path: PathBuf, commit: &str) -> Result<Self> {
        let added = git(
            top,
            [
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("--detach"),
                path.as_os_str(),
                OsStr::new(commit),
            ],
        );
        let worktree = Self { top, path };
        // On failure the guard still drops, clearing whatever git left behind.
        added.with_context(|| format!("Failed to check out commit {commit}"))?;
        Ok(worktree)
    }
}

impl Drop for Worktree<'_> {
    fn drop(&mut self) {
        let removed = git(
            self.top,
            [
                OsStr::new("worktree"),
                OsStr::new("remove"),
                OsStr::new("--force"),
                self.path.as_os_str(),
            ],
        );
        if removed.is_err() {
            let _ = std::fs::remove_dir_all(&self.path);
            let _ = git(self.top, ["worktree", "prune"]);
        }
    }
}

enum Built {
    Packed,
    AlreadyPresent,
}

/// Builds `release` of the plugin at `rel` in a temporary worktree and writes its package into
/// `output`, unless that file already holds this version.
fn build_release(
    top: &Path,
    rel: &str,
    release: &Release,
    output: &Path,
    expected_abi: Option<u32>,
    scratch: &TempDir,
) -> Result<Built> {
    let package = output.join(release.file_name());
    if read_manifest(&package).is_some_and(|manifest| {
        manifest.id == release.id
            && manifest.version.parse().ok().as_ref() == Some(&release.version)
    }) {
        return Ok(Built::AlreadyPresent);
    }

    let worktree = Worktree::add(top, scratch.0.join("worktree"), &release.commit)?;
    let built = scratch.0.join("built.ito");
    let target_dir = scratch.0.join("target");
    // A target directory the caller chose stays theirs.
    let own_target = std::env::var_os("CARGO_TARGET_DIR").is_some()
        || std::env::var_os("CARGO_BUILD_TARGET_DIR").is_some();
    pack_plugin_to(
        &worktree.path.join(rel),
        expected_abi,
        &PackDestination {
            package: Some(&built),
            cargo_target_dir: (!own_target).then_some(target_dir.as_path()),
        },
    )?;
    std::fs::copy(&built, &package)
        .with_context(|| format!("Failed to write {}", package.display()))?;
    Ok(Built::Packed)
}

/// Deletes the packages in `output` that `plans` doesn't select.
fn prune_output(output: &Path, plans: &[PluginPlan]) -> Result<()> {
    let needed: BTreeSet<String> = plans
        .iter()
        .flat_map(|plan| plan.releases.iter().map(Release::file_name))
        .collect();
    for entry in
        std::fs::read_dir(output).with_context(|| format!("Failed to read {}", output.display()))?
    {
        let path = entry.context("Failed to read directory entry")?.path();
        let selected = path
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| needed.contains(name));
        if path.extension().is_some_and(|ext| ext == "ito") && !selected {
            tracing::info!("Removing {}, which is no longer needed", path.display());
            std::fs::remove_file(&path)
                .with_context(|| format!("Failed to remove {}", path.display()))?;
        }
    }
    Ok(())
}

fn plugin_dirs(plugins: &Path) -> Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    for entry in std::fs::read_dir(plugins)
        .with_context(|| format!("Failed to read {}", plugins.display()))?
    {
        let path = entry.context("Failed to read directory entry")?.path();
        if path.join("Cargo.toml").is_file() && path.join("manifest.json").is_file() {
            dirs.push(
                path.canonicalize()
                    .context("Failed to resolve a plugin directory")?,
            );
        }
    }
    dirs.sort();
    Ok(dirs)
}

pub fn pack_compatible(request: &Request) -> Result<()> {
    let plugins = request
        .plugins
        .canonicalize()
        .with_context(|| format!("Failed to resolve {}", request.plugins.display()))?;
    let dirs = plugin_dirs(&plugins)?;
    if dirs.is_empty() {
        bail!(
            "No plugin directories (with Cargo.toml and manifest.json) in {}",
            plugins.display()
        );
    }

    // Plugin directories are resolved through symlinks, so they may live in a repository that
    // `--plugins` itself is outside of.
    let first = dirs.first().context("No plugin directories")?;
    let top = PathBuf::from(
        git_text(first, ["rev-parse", "--show-toplevel"])
            .with_context(|| format!("{} is not inside a git repository", first.display()))?,
    )
    .canonicalize()
    .context("Failed to resolve the repository root")?;
    if git_text(&top, ["rev-parse", "--is-shallow-repository"])? == "true" {
        bail!(
            "{} is a shallow clone, so older plugin versions can't be found; fetch the full \
             history first (`git fetch --unshallow`, or `fetch-depth: 0` for actions/checkout)",
            top.display()
        );
    }

    // Plan every plugin before building any, so a bad manifest fails before long builds.
    let plans = dirs
        .iter()
        .map(|dir| plan_plugin(&top, dir, &request.oldest_app_version))
        .collect::<Result<Vec<_>>>()?;

    let Mode::Build { output, prune } = &request.mode else {
        for plan in &plans {
            for release in &plan.releases {
                println!(
                    "{} {} {} {}",
                    plan.id, release.version_text, release.min_app_version_text, release.commit
                );
            }
        }
        return Ok(());
    };

    std::fs::create_dir_all(output)
        .with_context(|| format!("Failed to create {}", output.display()))?;
    if *prune {
        prune_output(output, &plans)?;
    }
    let scratch = TempDir::new()?;
    for plan in &plans {
        for release in &plan.releases {
            let built = build_release(
                &top,
                &plan.rel,
                release,
                output,
                request.expected_abi,
                &scratch,
            ).with_context(|| {
                format!(
                    "Failed to build {} {} at commit {}. If that version no longer works, set \
                     \"oldest_working_version\" in the plugin's manifest.json to the oldest one that does",
                    plan.id, release.version_text, release.commit
                )
            })?;
            match built {
                Built::Packed => tracing::info!("Built {} {}", plan.id, release.version_text),
                Built::AlreadyPresent => {
                    tracing::info!("Kept the existing {} {}", plan.id, release.version_text)
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(text: &str) -> Version {
        text.parse().unwrap_or_else(|error| panic!("{error}"))
    }

    fn release(id: &str, version_text: &str, min_app: &str, commit: &str) -> Release {
        Release {
            id: id.to_string(),
            version_text: version_text.to_string(),
            version: version(version_text),
            min_app_version_text: min_app.to_string(),
            min_app_version: version(min_app),
            commit: commit.to_string(),
        }
    }

    fn summary(releases: &[Release]) -> Vec<(&str, &str)> {
        releases
            .iter()
            .map(|r| (r.version_text.as_str(), r.commit.as_str()))
            .collect()
    }

    #[test]
    fn each_older_version_keeps_its_last_commit_and_the_list_is_newest_first() {
        // Newest commit first, as git prints it.
        let history = vec![
            release("p", "2.0.0", "1.8.0", "c9"),
            release("p", "1.10.0", "1.5.0", "c8"),
            release("p", "1.10.0", "1.5.0", "c7"),
            release("p", "1.9.0", "1.5.0", "c6"),
            release("p", "1.9.0", "1.4.0", "c5"),
        ];
        let older = older_releases(history, "p", &version("2.0.0"), None);
        assert_eq!(summary(&older), [("1.10.0", "c8"), ("1.9.0", "c6")]);
    }

    #[test]
    fn other_ids_newer_versions_and_versions_below_the_oldest_working_are_ignored() {
        let history = vec![
            release("p", "3.0.0", "1.9.0", "c8"),
            release("p", "2.0.0", "1.8.0", "c7"),
            release("other", "1.5.0", "1.0.0", "c6"),
            release("p", "1.5.0", "1.5.0", "c5"),
            release("p", "1.4.0", "1.0.0", "c4"),
        ];
        let older = older_releases(history, "p", &version("2.0.0"), Some(&version("1.5.0")));
        // 3.0.0 and 2.0.0 aren't older, "other" is another plugin, 1.4.0 is below the floor.
        assert_eq!(summary(&older), [("1.5.0", "c5")]);
    }

    fn pick(current_min: &str, older: &[(&str, &str)], oldest_app: &str) -> Vec<String> {
        let older = older
            .iter()
            .map(|(v, min)| release("p", v, min, "c"))
            .collect();
        select_needed(&version(current_min), older, &version(oldest_app))
            .into_iter()
            .map(|r| r.version_text)
            .collect()
    }

    #[test]
    fn a_version_is_kept_only_when_it_runs_on_an_older_ito_than_every_newer_one() {
        let older = [
            ("2.0.0", "1.8.0"), // same minimum as the current one: no app gains from it
            ("1.4.0", "1.5.1"),
            ("1.3.0", "1.5.1"), // no lower than 1.4.0
            ("1.2.0", "1.5.0"),
            ("1.1.0", "1.0.0"),
        ];
        assert_eq!(pick("1.8.0", &older, "1.0.0"), ["1.4.0", "1.2.0", "1.1.0"]);
    }

    #[test]
    fn the_walk_stops_once_the_oldest_supported_app_is_covered() {
        let older = [("1.4.0", "1.5.1"), ("1.2.0", "1.5.0"), ("1.1.0", "1.0.0")];
        // 1.5.1 <= 1.7.0, so nothing older is needed.
        assert_eq!(pick("1.8.0", &older, "1.7.0"), ["1.4.0"]);
        assert_eq!(pick("1.8.0", &older, "1.5.0"), ["1.4.0", "1.2.0"]);
        // The current version alone already covers the oldest supported app.
        assert!(pick("1.7.0", &older, "1.7.0").is_empty());
        assert!(pick("1.5.0", &older, "1.7.0").is_empty());
    }

    #[test]
    fn minimums_compare_as_numbers() {
        assert_eq!(pick("1.10.0", &[("1.0.0", "1.9.0")], "1.0.0"), ["1.0.0"]);
        assert!(pick("1.9.0", &[("1.0.0", "1.10.0")], "1.0.0").is_empty());
    }
}
