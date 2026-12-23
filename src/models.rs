use std::fmt;
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// A dotted numeric version such as `2.10.0`, compared component by component as numbers, so
/// `2.10.0` is above `2.9.0`. Missing trailing components count as zero: `2.1` equals `2.1.0`.
///
/// Unlike the lenient parser the minimum-version check uses, this one refuses anything that isn't
/// digits and dots, because it decides which version is newest.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(Vec<u64>);

impl FromStr for Version {
    type Err = VersionError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut parts = text
            .split('.')
            .map(|part| {
                if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
                    return None;
                }
                part.parse::<u64>().ok()
            })
            .collect::<Option<Vec<u64>>>()
            .ok_or_else(|| VersionError {
                text: text.to_string(),
            })?;
        while parts.last() == Some(&0) {
            parts.pop();
        }
        Ok(Self(parts))
    }
}

impl fmt::Display for Version {
    /// At least three components, so `2.1` prints as `2.1.0`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = self.0.iter().copied().chain(std::iter::repeat(0));
        for index in 0..self.0.len().max(3) {
            if index > 0 {
                f.write_str(".")?;
            }
            write!(f, "{}", parts.next().unwrap_or_default())?;
        }
        Ok(())
    }
}

impl Serialize for Version {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Version {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// A version that isn't dot-separated whole numbers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionError {
    text: String,
}

impl fmt::Display for VersionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "\"{}\" is not a dotted version number such as 1.2.3",
            self.text
        )
    }
}

impl std::error::Error for VersionError {}

/// The most characters a summary may have, so it fits one row under the plugin's name in Ito.
pub const MAX_SUMMARY_CHARS: usize = 80;

/// A one-line description of what a plugin connects to, such as "Comics and manga server".
///
/// Ito shows it under the plugin's name as written and never translates it. Construction checks
/// that it is one trimmed, non-empty line of at most [`MAX_SUMMARY_CHARS`] characters, so a
/// manifest or index holding any other value fails to load.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(try_from = "String", into = "String")]
pub struct Summary(String);

impl TryFrom<String> for Summary {
    type Error = SummaryError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.is_empty() {
            return Err(SummaryError::Empty);
        }
        if value.trim() != value {
            return Err(SummaryError::SurroundingWhitespace);
        }
        if value.chars().any(char::is_control) {
            return Err(SummaryError::ControlCharacter);
        }
        let chars = value.chars().count();
        if chars > MAX_SUMMARY_CHARS {
            return Err(SummaryError::TooLong { chars });
        }
        Ok(Self(value))
    }
}

impl From<Summary> for String {
    fn from(summary: Summary) -> Self {
        summary.0
    }
}

/// Why a manifest's `summary` was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummaryError {
    Empty,
    SurroundingWhitespace,
    ControlCharacter,
    TooLong { chars: usize },
}

impl fmt::Display for SummaryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("summary is empty; leave it out instead"),
            Self::SurroundingWhitespace => f.write_str("summary starts or ends with whitespace"),
            Self::ControlCharacter => {
                f.write_str("summary must be one line without control characters")
            }
            Self::TooLong { chars } => write!(
                f,
                "summary has {chars} characters; the most is {MAX_SUMMARY_CHARS}"
            ),
        }
    }
}

impl std::error::Error for SummaryError {}

#[derive(Deserialize, Debug)]
pub struct CargoToml {
    pub package: CargoPackage,
}

#[derive(Deserialize, Debug)]
pub struct CargoPackage {
    pub name: String,
}

#[derive(Deserialize, Debug)]
pub struct CargoLock {
    #[serde(default)]
    pub package: Vec<LockedPackage>,
}

#[derive(Deserialize, Debug)]
pub struct LockedPackage {
    pub name: String,
    pub version: String,
    pub source: Option<String>,
    #[serde(default)]
    pub dependencies: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    pub version: String, // String instead of Int to match semver
    pub min_app_version: String,
    /// The oldest version of this plugin that still works, such as "2.4.4". Set it when a site
    /// change breaks every older release: `repo` and `pack-compatible` then never serve those.
    /// Author metadata, so it stays out of the repository index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_working_version: Option<Version>,
    pub url: Option<String>,
    #[serde(rename = "sourceUrl")]
    pub source_url: Option<String>,
    #[serde(rename = "contentRating")]
    pub content_rating: Option<i32>,
    pub nsfw: Option<i32>,
    pub language: Option<String>,
    pub languages: Option<Vec<String>>,
    /// The plugin's primary kind, "manga", "anime" or "novel". Older hosts read only this.
    #[serde(rename = "type")]
    pub plugin_type: String,
    /// Every kind the plugin serves. Written by `pack` from the module's `ito_supported_kinds`
    /// (ABI 2 and later); hosts read `type` alone without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kinds: Option<Vec<String>>,
    pub author: Option<String>,
    pub description: Option<String>,
    /// One line shown under the plugin's name in Ito's plugin lists. Optional; copied into the
    /// repository index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<Summary>,
    pub tags: Option<Vec<String>>,
    pub archived: Option<bool>,
    pub archived_reason: Option<String>,
    pub archived_date: Option<String>,
    /// The ABI the plugin was built for. Written by `pack` from the module's `ito_abi_version`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abi: Option<u32>,
    /// The SDK the plugin was built with, such as "ito-rs 0.1.0". Written by `pack`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk: Option<String>,
    /// Every function the plugin imports, as "module.name". Written by `pack`; hosts compare it
    /// with the functions they provide before downloading the plugin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imports: Option<Vec<String>>,
    /// The optional capabilities the plugin implements (`sync_push`, `sync_pull`, `actions`,
    /// `pages`, `user_origin`, `action_inputs`, `action_host_steps`, `sync_categories_scoped`),
    /// from the module's `ito_features` export. Written by `pack`, and
    /// absent when the plugin implements none; Ito reads the module itself as authoritative.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub features: Option<Vec<String>>,
}

impl PluginManifest {
    /// Fails when `oldest_working_version` is above `version`, since no release could then work.
    pub fn check_oldest_working_version(&self) -> Result<()> {
        let Some(oldest) = &self.oldest_working_version else {
            return Ok(());
        };
        let version: Version = self.version.parse().with_context(|| {
            format!(
                "version {:?} can't be compared with oldest_working_version",
                self.version
            )
        })?;
        if *oldest > version {
            bail!(
                "oldest_working_version {oldest} is above the plugin's version {}",
                self.version
            );
        }
        Ok(())
    }

    /// Records the kinds the module serves. `type` stays the author's primary kind when it is one
    /// of them, and becomes the first otherwise.
    pub fn set_kinds(&mut self, kinds: &[&str]) {
        if !kinds.contains(&self.plugin_type.as_str())
            && let Some(first) = kinds.first()
        {
            tracing::info!(
                "Manifest type \"{}\" is not a kind the plugin serves; using \"{first}\".",
                self.plugin_type
            );
            self.plugin_type = (*first).to_string();
        }
        self.kinds = Some(kinds.iter().map(|kind| kind.to_string()).collect());
    }
}

/// One installable release of a package: the fields that differ between versions.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct RepoVersion {
    pub version: String,
    pub min_app_version: String,
    pub download_url: String,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abi: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imports: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kinds: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub features: Option<Vec<String>>,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct RepoPackage {
    pub id: String,
    pub name: String,
    pub version: String,
    pub min_app_version: String,
    pub download_url: String,
    pub icon_url: Option<String>,
    pub sha256: String,
    #[serde(rename = "type")]
    pub plugin_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kinds: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<Summary>,
    pub archived: Option<bool>,
    pub archived_reason: Option<String>,
    pub archived_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abi: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imports: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub features: Option<Vec<String>>,
    /// Every served version, newest first, including the one in the fields above. Left out when
    /// only one version is served. The fields above are what apps that predate this list install.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub versions: Option<Vec<RepoVersion>>,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct RepoIndex {
    pub repo_name: String,
    pub repo_url: String,
    pub description: String,
    pub packages: Vec<RepoPackage>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_plugin_manifest_deserialization() -> Result<(), serde_json::Error> {
        let json = r#"{
            "id": "com.example.plugin",
            "name": "Example Plugin",
            "version": "1.0.0",
            "min_app_version": "1.0.0",
            "type": "manga",
            "author": "Me"
        }"#;

        let manifest: PluginManifest = serde_json::from_str(json)?;
        assert_eq!(manifest.id, "com.example.plugin");
        assert_eq!(manifest.name, "Example Plugin");
        assert_eq!(manifest.plugin_type, "manga");
        assert_eq!(manifest.author, Some("Me".to_string()));
        Ok(())
    }

    #[test]
    fn kinds_keep_the_authors_primary_kind_when_it_is_served() -> Result<(), serde_json::Error> {
        let json = r#"{"id": "p", "name": "P", "version": "1.0.0", "min_app_version": "1.0.0", "type": "novel"}"#;
        let mut manifest: PluginManifest = serde_json::from_str(json)?;
        assert!(!serde_json::to_string(&manifest)?.contains("kinds"));

        manifest.set_kinds(&["manga", "novel"]);
        assert_eq!(manifest.plugin_type, "novel");
        assert_eq!(
            manifest.kinds.as_deref(),
            Some(&["manga".to_string(), "novel".to_string()][..])
        );

        manifest.set_kinds(&["anime"]);
        assert_eq!(manifest.plugin_type, "anime");
        let written: serde_json::Value = serde_json::from_str(&serde_json::to_string(&manifest)?)?;
        assert_eq!(written["type"], "anime");
        assert_eq!(written["kinds"], serde_json::json!(["anime"]));
        Ok(())
    }

    fn with_summary(summary: &str) -> Result<PluginManifest, serde_json::Error> {
        serde_json::from_value(serde_json::json!({
            "id": "p", "name": "P", "version": "1.0.0", "min_app_version": "1.0.0",
            "type": "manga", "summary": summary
        }))
    }

    #[test]
    fn a_one_line_summary_is_kept_and_written_back() -> Result<(), serde_json::Error> {
        let manifest = with_summary("Comics and manga server")?;
        let written: serde_json::Value = serde_json::to_value(&manifest)?;
        assert_eq!(written["summary"], "Comics and manga server");

        // The limit counts characters, not bytes.
        assert!(with_summary(&"漫".repeat(MAX_SUMMARY_CHARS)).is_ok());
        Ok(())
    }

    #[test]
    fn a_manifest_without_a_summary_writes_none() -> Result<(), serde_json::Error> {
        let json = r#"{"id": "p", "name": "P", "version": "1.0.0", "min_app_version": "1.0.0", "type": "manga"}"#;
        let manifest: PluginManifest = serde_json::from_str(json)?;
        assert!(serde_json::to_value(&manifest)?.get("summary").is_none());
        Ok(())
    }

    #[test]
    fn a_summary_that_is_not_one_short_trimmed_line_is_refused() {
        let too_long = "a".repeat(MAX_SUMMARY_CHARS + 1);
        for (summary, reason) in [
            ("", "empty"),
            (" Comics", "whitespace"),
            ("Comics ", "whitespace"),
            ("Comics\nand manga", "one line"),
            ("Comics\tand manga", "one line"),
            (too_long.as_str(), "81 characters"),
        ] {
            let error = with_summary(summary).err().map(|error| error.to_string());
            assert!(
                error
                    .as_deref()
                    .is_some_and(|message| message.contains(reason)),
                "{summary:?} gave {error:?}, expected a refusal mentioning {reason:?}"
            );
        }
    }

    #[test]
    fn versions_compare_as_numbers_per_component() -> anyhow::Result<()> {
        let parse = |text: &str| text.parse::<Version>();
        assert!(parse("2.10.0")? > parse("2.9.0")?);
        assert!(parse("2.9.12")? < parse("2.10")?);
        assert!(parse("1.0.1")? > parse("1.0")?);
        assert_eq!(parse("2.1")?, parse("2.1.0")?);
        assert_eq!(parse("2.1")?.to_string(), "2.1.0");
        assert_eq!(parse("1.2.3.4")?.to_string(), "1.2.3.4");
        Ok(())
    }

    #[test]
    fn versions_must_be_dotted_numbers() {
        for text in [
            "",
            "1.",
            ".1",
            "1..2",
            "1.2-beta",
            "v1.2",
            "1.2+3",
            "1.x",
            "-1",
            " 1",
            "1.2.99999999999999999999",
        ] {
            assert!(
                text.parse::<Version>().is_err(),
                "{text:?} should be refused"
            );
        }
    }

    fn with_oldest_working(oldest: &str) -> Result<PluginManifest, serde_json::Error> {
        serde_json::from_value(serde_json::json!({
            "id": "p", "name": "P", "version": "2.5.0", "min_app_version": "1.0.0",
            "type": "manga", "oldest_working_version": oldest
        }))
    }

    #[test]
    fn oldest_working_version_is_a_dotted_version_not_above_the_version() -> anyhow::Result<()> {
        assert!(
            with_oldest_working("2.4.4")?
                .check_oldest_working_version()
                .is_ok()
        );
        assert!(
            with_oldest_working("2.5.0")?
                .check_oldest_working_version()
                .is_ok()
        );
        assert!(
            with_oldest_working("2.10.0")?
                .check_oldest_working_version()
                .is_err()
        );
        assert!(with_oldest_working("2.4-beta").is_err());
        let written = serde_json::to_value(with_oldest_working("2.4.4")?)?;
        assert_eq!(written["oldest_working_version"], "2.4.4");
        let none: PluginManifest = serde_json::from_str(
            r#"{"id": "p", "name": "P", "version": "1.0.0", "min_app_version": "1.0.0", "type": "manga"}"#,
        )?;
        assert!(
            serde_json::to_value(&none)?
                .get("oldest_working_version")
                .is_none()
        );
        Ok(())
    }
}
