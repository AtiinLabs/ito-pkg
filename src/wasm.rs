//! What a plugin's WebAssembly module needs from the host, and the ABI it was built for.

use anyhow::{Context, Result, bail};
use std::collections::BTreeSet;
use wasmparser::{
    CompositeInnerType, ExternalKind, FuncType, FunctionBody, Operator, Parser, Payload, TypeRef,
    ValType,
};

/// The host functions an Ito host provides, by module. Keep in step with ito-runner's import
/// table (`WasmBridge.buildImportTable`): a plugin importing anything else can't load.
pub const HOST_IMPORTS: &[(&str, &[&str])] = &[
    (
        "ito:core/net",
        &[
            "fetch",
            "fetch_v2",
            "fetch_batch",
            "fetch_v3",
            "fetch_batch_v3",
            "fetch_read",
        ],
    ),
    (
        "ito:core/html",
        &[
            "parse",
            "select",
            "text",
            "attr",
            "free",
            "own_text",
            "html_content",
            "outer_html",
        ],
    ),
    ("ito:core/std", &["print"]),
    ("ito:core/defaults", &["set", "get", "remove", "set_secret"]),
    ("ito:core/env", &["get_languages"]),
    (
        "ito:core/webview",
        &[
            "webview_load_url",
            "webview_execute_js",
            "webview_read_result",
        ],
    ),
    ("ito:core/script", &["eval_v1", "read_v1"]),
    ("ito:core/protected", &["call_v1", "read_v1"]),
    ("ito:core/cookies", &["call_v1", "read_v1"]),
    ("ito:core/verify", &["call_v1", "read_v1"]),
    ("ito:core/clock", &["now_v1"]),
];

/// The module of the clock import, added in Ito 1.9. Hosts older than that don't provide it.
const CLOCK_MODULE: &str = "ito:core/clock";

/// The first Ito release that provides the clock import and reads `ito_features`.
pub const FEATURES_MIN_APP_VERSION: [u64; 3] = [1, 9, 0];

/// The export the SDK adds with the plugin's ABI version.
const ABI_EXPORT: &str = "ito_abi_version";

/// The export the SDK adds, from ABI 2, with the kinds the plugin serves as a bitmask.
const KINDS_EXPORT: &str = "ito_supported_kinds";

/// The export the SDK adds, from Ito 1.9, with the optional capabilities the plugin implements as
/// a bitmask. Modules built before it have no such export and implement none.
const FEATURES_EXPORT: &str = "ito_features";

/// Media kinds by bit in `ito_supported_kinds`, as manifests name them.
pub const KINDS: [&str; 3] = ["manga", "anime", "novel"];

/// Capabilities by bit in `ito_features`, as manifests name them.
pub const FEATURES: [&str; 8] = [
    "sync_push",
    "sync_pull",
    "actions",
    "pages",
    "user_origin",
    "action_inputs",
    "action_host_steps",
    "sync_categories_scoped",
];

/// The ABI a plugin built before `ito_abi_version` existed was built for.
pub const UNVERSIONED_ABI: u32 = 1;

pub struct WasmInterface {
    /// Every import, as (module, name).
    pub imports: Vec<(String, String)>,
    /// The constant `ito_abi_version` returns, if the module exports it.
    pub abi_export: Option<u32>,
    /// The constant `ito_supported_kinds` returns, if the module exports it.
    pub kinds_export: Option<u32>,
    /// The constant `ito_features` returns, if the module exports it.
    pub features_export: Option<u32>,
    /// Whether the module has a start section, which runs code at instantiation, before the
    /// host has called any export.
    pub has_start_section: bool,
}

impl WasmInterface {
    pub fn read(bytes: &[u8]) -> Result<Self> {
        let mut imports = Vec::new();
        let mut has_start_section = false;
        // Function types by type index, and the type index of every function: imports first, then
        // the module's own, which is the order of the function index space.
        let mut types: Vec<Option<FuncType>> = Vec::new();
        let mut function_types: Vec<u32> = Vec::new();
        let mut imported_functions = 0u32;
        let mut defined_functions = 0u32;
        let mut abi_function = None;
        let mut abi_export = None;
        let mut kinds_function = None;
        let mut kinds_export = None;
        let mut features_function = None;
        let mut features_export = None;

        for payload in Parser::new(0).parse_all(bytes) {
            match payload.context("Invalid WebAssembly module")? {
                Payload::TypeSection(reader) => {
                    for group in reader {
                        for ty in group.context("Invalid type")?.into_types() {
                            types.push(match ty.composite_type.inner {
                                CompositeInnerType::Func(func) => Some(func),
                                _ => None,
                            });
                        }
                    }
                }
                Payload::ImportSection(reader) => {
                    for import in reader.into_imports() {
                        let import = import.context("Invalid import")?;
                        if let TypeRef::Func(ty) | TypeRef::FuncExact(ty) = import.ty {
                            imported_functions += 1;
                            function_types.push(ty);
                        }
                        imports.push((import.module.to_string(), import.name.to_string()));
                    }
                }
                Payload::FunctionSection(reader) => {
                    for ty in reader {
                        function_types.push(ty.context("Invalid function")?);
                    }
                }
                Payload::ExportSection(reader) => {
                    for export in reader {
                        let export = export.context("Invalid export")?;
                        if export.kind == ExternalKind::Func {
                            let (name, slot) = match export.name {
                                ABI_EXPORT => (ABI_EXPORT, &mut abi_function),
                                KINDS_EXPORT => (KINDS_EXPORT, &mut kinds_function),
                                FEATURES_EXPORT => (FEATURES_EXPORT, &mut features_function),
                                _ => continue,
                            };
                            require_nullary_i32(name, export.index, &function_types, &types)?;
                            *slot = Some(export.index);
                        }
                    }
                }
                Payload::CodeSectionEntry(body) => {
                    let index = Some(imported_functions + defined_functions);
                    if abi_function == index {
                        abi_export = Some(constant_result(&body, ABI_EXPORT)?);
                    }
                    if kinds_function == index {
                        kinds_export = Some(constant_result(&body, KINDS_EXPORT)?);
                    }
                    if features_function == index {
                        features_export = Some(constant_result(&body, FEATURES_EXPORT)?);
                    }
                    defined_functions += 1;
                }
                Payload::StartSection { .. } => has_start_section = true,
                _ => {}
            }
        }

        if abi_function.is_some() && abi_export.is_none() {
            bail!("{ABI_EXPORT} must be defined in the module, not imported");
        }
        if kinds_function.is_some() && kinds_export.is_none() {
            bail!("{KINDS_EXPORT} must be defined in the module, not imported");
        }
        if features_function.is_some() && features_export.is_none() {
            bail!("{FEATURES_EXPORT} must be defined in the module, not imported");
        }
        Ok(Self {
            imports,
            abi_export,
            kinds_export,
            features_export,
            has_start_section,
        })
    }

    /// The ABI the plugin was built for: its `ito_abi_version`, or 1 without one.
    pub fn abi(&self) -> u32 {
        self.abi_export.unwrap_or(UNVERSIONED_ABI)
    }

    /// Fails unless the module is built for the ABI the caller expects. `None` accepts any.
    fn require_abi(&self, expected: Option<u32>) -> Result<()> {
        match expected {
            Some(expected) if expected != self.abi() => bail!(
                "The plugin is built for ABI {}, but ABI {expected} is expected",
                self.abi()
            ),
            _ => Ok(()),
        }
    }

    /// Fails when the module has a start section. Hosts instantiate a plugin before calling any
    /// of its exports, so start-section code would run outside the host's calls.
    fn require_no_start_section(&self) -> Result<()> {
        if self.has_start_section {
            bail!("The plugin has a start section; modules must do their work only in exports");
        }
        Ok(())
    }

    /// Reads a module and refuses what no Ito host can run: an invalid module, a start section,
    /// imports no host provides, or an ABI other than `expected_abi` when one is required. `pack`
    /// and `verify` both go through this, so they can't disagree about what is acceptable.
    pub fn inspect(bytes: &[u8], expected_abi: Option<u32>) -> Result<Self> {
        let interface = Self::read(bytes)?;
        interface.require_no_start_section()?;
        let unknown_imports = interface.unknown_imports();
        if !unknown_imports.is_empty() {
            bail!(
                "The plugin imports functions no Ito host provides: {}",
                unknown_imports.join(", ")
            );
        }
        interface.require_abi(expected_abi)?;
        Ok(interface)
    }

    /// The kinds the plugin serves, in `KINDS` order: from `ito_supported_kinds`, which ABI 2
    /// plugins must export. None for older plugins, which serve their manifest `type`; hosts
    /// ignore the export below ABI 2, so it is ignored here too.
    pub fn kinds(&self) -> Result<Option<Vec<&'static str>>> {
        if self.abi() < 2 {
            return Ok(None);
        }
        let Some(mask) = self.kinds_export else {
            bail!("An ABI {} plugin must export {KINDS_EXPORT}", self.abi());
        };
        let known = (1u32 << KINDS.len()) - 1;
        if mask == 0 || mask & !known != 0 {
            bail!("{KINDS_EXPORT} must name at least one of {KINDS:?}, got {mask:#b}");
        }
        Ok(Some(
            KINDS
                .iter()
                .enumerate()
                .filter(|(bit, _)| mask & 1 << bit != 0)
                .map(|(_, kind)| *kind)
                .collect(),
        ))
    }

    /// The capabilities the plugin implements, in `FEATURES` order, from `ito_features`. Empty for
    /// a module without the export. Fails on a bit no capability is named for: a manifest can't
    /// record it, and a newer packer is needed to.
    pub fn features(&self) -> Result<Vec<&'static str>> {
        let mask = self.features_export.unwrap_or(0);
        let known = (1u32 << FEATURES.len()) - 1;
        if mask & !known != 0 {
            bail!(
                "{FEATURES_EXPORT} sets bits this ito-pkg has no feature for ({:#b}); update ito-pkg",
                mask & !known
            );
        }
        Ok(FEATURES
            .iter()
            .enumerate()
            .filter(|(bit, _)| mask & 1 << bit != 0)
            .map(|(_, feature)| *feature)
            .collect())
    }

    /// Imports no Ito host provides, as "module.name", sorted.
    pub fn unknown_imports(&self) -> Vec<String> {
        let unknown: BTreeSet<String> = self
            .imports
            .iter()
            .filter(|(module, name)| {
                !HOST_IMPORTS.iter().any(|(host_module, names)| {
                    host_module == module && names.contains(&name.as_str())
                })
            })
            .map(|(module, name)| format!("{module}.{name}"))
            .collect();
        unknown.into_iter().collect()
    }

    /// Every import, as "module.name", sorted and without duplicates. Hosts compare this with the
    /// functions they provide before downloading the plugin.
    pub fn import_names(&self) -> Vec<String> {
        let names: BTreeSet<String> = self
            .imports
            .iter()
            .map(|(module, name)| format!("{module}.{name}"))
            .collect();
        names.into_iter().collect()
    }
}

/// Fails when a package needs Ito 1.9 or later (it imports the clock or implements a feature) but
/// its `min_app_version` allows an older app to install it. `imports` are "module.name" names.
/// Packages that need nothing newer aren't looked at, so their version text is never parsed.
pub fn require_min_app_version(
    min_app_version: &str,
    imports: &[String],
    features: &[&str],
) -> Result<()> {
    let mut needs = Vec::new();
    if imports.iter().any(|name| {
        name.strip_prefix(CLOCK_MODULE)
            .is_some_and(|rest| rest.starts_with('.'))
    }) {
        needs.push(format!("imports the {CLOCK_MODULE} functions"));
    }
    if !features.is_empty() {
        needs.push(format!("implements the features {}", features.join(", ")));
    }
    if needs.is_empty() {
        return Ok(());
    }
    let [major, minor, patch] = FEATURES_MIN_APP_VERSION;
    if parse_version(min_app_version)? < FEATURES_MIN_APP_VERSION {
        bail!(
            "The plugin {}, so min_app_version must be at least {major}.{minor}.{patch}, not \"{min_app_version}\"",
            needs.join(" and ")
        );
    }
    Ok(())
}

/// "1.9" or "1.9.0" as numbers, with missing parts zero and a "-pre" or "+build" suffix ignored.
fn parse_version(text: &str) -> Result<[u64; 3]> {
    let core = text.split(['-', '+']).next().unwrap_or_default();
    let mut parts = [0u64; 3];
    for (index, part) in core.split('.').enumerate() {
        let number = part
            .parse::<u64>()
            .ok()
            .with_context(|| format!("min_app_version \"{text}\" is not a version number"))?;
        if let Some(slot) = parts.get_mut(index) {
            *slot = number;
        }
    }
    Ok(parts)
}

/// Fails unless the function at `index` is `() -> i32`, the type hosts call `export` through.
fn require_nullary_i32(
    export: &str,
    index: u32,
    function_types: &[u32],
    types: &[Option<FuncType>],
) -> Result<()> {
    let signature = function_types
        .get(index as usize)
        .and_then(|ty| types.get(*ty as usize))
        .and_then(Option::as_ref)
        .with_context(|| format!("{export} refers to a function with no known type"))?;
    if signature.params().is_empty() && signature.results() == [ValType::I32] {
        return Ok(());
    }
    let list = |types: &[ValType]| {
        types
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    };
    bail!(
        "{export} must be a function () -> i32, but it is ({}) -> ({})",
        list(signature.params()),
        list(signature.results())
    )
}

/// The value of a function whose body is a single `i32.const`, as the SDK's `ito_abi_version`,
/// `ito_supported_kinds` and `ito_features` are.
fn constant_result(body: &FunctionBody, export: &str) -> Result<u32> {
    let mut operators = body
        .get_operators_reader()
        .context("Invalid function body")?;
    let first = operators.read().context("Invalid function body")?;
    let second = operators.read().context("Invalid function body")?;
    match (first, second) {
        (Operator::I32Const { value }, Operator::End) if operators.eof() => Ok(value as u32),
        _ => bail!("{export} must return a constant"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn module(body: &str) -> Result<WasmInterface> {
        let bytes = wat::parse_str(format!("(module {body})"))?;
        WasmInterface::read(&bytes)
    }

    #[test]
    fn reads_the_abi_constant_and_the_imports() -> Result<()> {
        let interface = module(
            r#"
            (import "ito:core/net" "fetch_v2" (func (param i32 i32 i32 i32) (result i32)))
            (import "ito:core/html" "parse" (func (param i32 i32) (result i32)))
            (import "ito:core/net" "fetch_read" (func (param i32)))
            (import "ito:core/net" "fetch_batch" (func (param i32 i32) (result i32)))
            (import "ito:core/net" "fetch_v3" (func (param i32 i32) (result i32)))
            (import "ito:core/script" "eval_v1" (func (param i32 i32) (result i32)))
            (import "ito:core/protected" "call_v1" (func (param i32 i32) (result i32)))
            (import "ito:core/cookies" "call_v1" (func (param i32 i32) (result i32)))
            (import "ito:core/verify" "read_v1" (func (param i32 i32) (result i32)))
            (func (export "ito_abi_version") (result i32) i32.const 3)
            "#,
        )?;

        assert_eq!(interface.abi(), 3);
        assert_eq!(
            interface.import_names(),
            vec![
                "ito:core/cookies.call_v1",
                "ito:core/html.parse",
                "ito:core/net.fetch_batch",
                "ito:core/net.fetch_read",
                "ito:core/net.fetch_v2",
                "ito:core/net.fetch_v3",
                "ito:core/protected.call_v1",
                "ito:core/script.eval_v1",
                "ito:core/verify.read_v1"
            ]
        );
        assert!(interface.unknown_imports().is_empty());
        Ok(())
    }

    #[test]
    fn a_module_without_the_abi_export_is_abi_1() -> Result<()> {
        let interface = module(r#"(func (export "get_home") (result i64) i64.const 0)"#)?;
        assert_eq!(interface.abi_export, None);
        assert_eq!(interface.abi(), UNVERSIONED_ABI);
        Ok(())
    }

    #[test]
    fn imports_no_host_provides_are_named() -> Result<()> {
        let interface = module(
            r#"
            (import "ito:core/net" "fetch_v9" (func))
            (import "wasi_snapshot_preview1" "fd_write" (func (param i32 i32 i32 i32) (result i32)))
            (import "ito:core/std" "print" (func (param i32 i32)))
            "#,
        )?;
        assert_eq!(
            interface.unknown_imports(),
            vec!["ito:core/net.fetch_v9", "wasi_snapshot_preview1.fd_write"]
        );
        Ok(())
    }

    #[test]
    fn an_abi_export_that_is_not_a_constant_is_rejected() {
        let result = module(
            r#"
            (global $g (mut i32) (i32.const 1))
            (func (export "ito_abi_version") (result i32) global.get $g)
            "#,
        );
        assert!(result.is_err());
    }

    #[test]
    fn reads_the_kinds_a_plugin_serves() -> Result<()> {
        let interface = module(
            r#"
            (func (export "ito_abi_version") (result i32) i32.const 2)
            (func (export "ito_supported_kinds") (result i32) i32.const 5)
            "#,
        )?;
        assert_eq!(interface.kinds()?, Some(vec!["manga", "novel"]));
        let older = module(r#"(func (export "get_home") (result i64) i64.const 0)"#)?;
        assert_eq!(older.kinds()?, None);
        // Hosts read kinds from ABI 2 on, so an older module's export is not recorded.
        let early = module(r#"(func (export "ito_supported_kinds") (result i32) i32.const 4)"#)?;
        assert_eq!(early.kinds()?, None);
        Ok(())
    }

    #[test]
    fn an_abi_2_plugin_must_name_known_kinds() -> Result<()> {
        let undeclared = module(r#"(func (export "ito_abi_version") (result i32) i32.const 2)"#)?;
        assert!(undeclared.kinds().is_err());
        for mask in [0, 8, 9] {
            let interface = module(&format!(
                r#"
                (func (export "ito_abi_version") (result i32) i32.const 2)
                (func (export "ito_supported_kinds") (result i32) i32.const {mask})
                "#
            ))?;
            assert!(interface.kinds().is_err(), "mask {mask}");
        }
        let computed = module(
            r#"
            (global $g (mut i32) (i32.const 1))
            (func (export "ito_supported_kinds") (result i32) global.get $g)
            "#,
        );
        assert!(computed.is_err());
        Ok(())
    }

    #[test]
    fn a_start_section_is_detected_and_refused() -> Result<()> {
        let started = module(r#"(func $init) (start $init)"#)?;
        assert!(started.has_start_section);
        assert!(started.require_no_start_section().is_err());

        let plain = module(r#"(func $init) (func (export "get_home") (result i64) i64.const 0)"#)?;
        assert!(!plain.has_start_section);
        assert!(plain.require_no_start_section().is_ok());
        Ok(())
    }

    const ABI_3: &str = r#"
        (import "ito:core/net" "fetch_v2" (func (param i32 i32 i32 i32) (result i32)))
        (func (export "ito_abi_version") (result i32) i32.const 3)
        (func (export "ito_supported_kinds") (result i32) i32.const 1)
    "#;

    fn wasm(body: &str) -> Result<Vec<u8>> {
        Ok(wat::parse_str(format!("(module {body})"))?)
    }

    #[test]
    fn inspection_accepts_a_conforming_module_with_or_without_an_expectation() -> Result<()> {
        let bytes = wasm(ABI_3)?;
        assert_eq!(WasmInterface::inspect(&bytes, None)?.abi(), 3);
        assert_eq!(WasmInterface::inspect(&bytes, Some(3))?.abi(), 3);
        Ok(())
    }

    #[test]
    fn inspection_refuses_another_abi_than_expected() -> Result<()> {
        let error = WasmInterface::inspect(&wasm(ABI_3)?, Some(2))
            .err()
            .map(|e| e.to_string());
        assert_eq!(
            error.as_deref(),
            Some("The plugin is built for ABI 3, but ABI 2 is expected")
        );
        Ok(())
    }

    #[test]
    fn inspection_refuses_a_start_section() -> Result<()> {
        let bytes = wasm(&format!("{ABI_3} (func $init) (start $init)"))?;
        assert!(WasmInterface::inspect(&bytes, None).is_err());
        assert!(WasmInterface::inspect(&bytes, Some(3)).is_err());
        Ok(())
    }

    #[test]
    fn inspection_refuses_an_abi_export_that_takes_a_parameter() -> Result<()> {
        let bytes = wasm(
            r#"
            (func (export "ito_abi_version") (param i32) (result i32) i32.const 3)
            (func (export "ito_supported_kinds") (result i32) i32.const 1)
            "#,
        )?;
        let error = WasmInterface::inspect(&bytes, None)
            .err()
            .map(|e| e.to_string());
        assert_eq!(
            error.as_deref(),
            Some("ito_abi_version must be a function () -> i32, but it is (i32) -> (i32)")
        );
        Ok(())
    }

    #[test]
    fn inspection_refuses_a_kinds_export_that_returns_i64() -> Result<()> {
        let bytes = wasm(
            r#"
            (func (export "ito_abi_version") (result i32) i32.const 3)
            (func (export "ito_supported_kinds") (result i64) i64.const 1)
            "#,
        )?;
        let error = WasmInterface::inspect(&bytes, None)
            .err()
            .map(|e| e.to_string());
        assert_eq!(
            error.as_deref(),
            Some("ito_supported_kinds must be a function () -> i32, but it is () -> (i64)")
        );
        Ok(())
    }

    #[test]
    fn inspection_refuses_an_export_with_extra_results() -> Result<()> {
        let bytes = wasm(
            r#"
            (func (export "ito_abi_version") (result i32 i32) i32.const 3 i32.const 0)
            "#,
        )?;
        assert!(WasmInterface::inspect(&bytes, None).is_err());
        Ok(())
    }

    #[test]
    fn inspection_refuses_imports_no_host_provides() -> Result<()> {
        let bytes = wasm(&format!(
            r#"(import "wasi_snapshot_preview1" "fd_write" (func (param i32 i32 i32 i32) (result i32))) {ABI_3}"#
        ))?;
        let error = WasmInterface::inspect(&bytes, None)
            .err()
            .map(|e| e.to_string());
        assert!(
            error
                .as_deref()
                .is_some_and(|message| message.contains("wasi_snapshot_preview1.fd_write"))
        );
        Ok(())
    }

    #[test]
    fn the_expected_abi_must_match_when_given() -> Result<()> {
        let abi_3 = module(r#"(func (export "ito_abi_version") (result i32) i32.const 3)"#)?;
        assert!(abi_3.require_abi(None).is_ok());
        assert!(abi_3.require_abi(Some(3)).is_ok());
        assert!(abi_3.require_abi(Some(2)).is_err());

        // A module without the export is ABI 1 and is held to the expectation like any other.
        let unversioned = module(r#"(func (export "get_home") (result i64) i64.const 0)"#)?;
        assert!(unversioned.require_abi(Some(1)).is_ok());
        assert!(unversioned.require_abi(Some(3)).is_err());
        Ok(())
    }

    const ITO_19: &str = r#"
        (import "ito:core/clock" "now_v1" (func (result i64)))
        (func (export "ito_abi_version") (result i32) i32.const 3)
        (func (export "ito_supported_kinds") (result i32) i32.const 1)
    "#;

    #[test]
    fn reads_the_features_a_plugin_implements() -> Result<()> {
        let interface = module(&format!(
            r#"{ITO_19} (func (export "ito_features") (result i32) i32.const 21)"#
        ))?;
        assert_eq!(interface.features_export, Some(21));
        assert_eq!(
            interface.features()?,
            vec!["sync_push", "actions", "user_origin"]
        );

        let none = module(&format!(
            r#"{ITO_19} (func (export "ito_features") (result i32) i32.const 0)"#
        ))?;
        assert!(none.features()?.is_empty());

        let amended = module(&format!(
            r#"{ITO_19} (func (export "ito_features") (result i32) i32.const 228)"#
        ))?;
        assert_eq!(
            amended.features()?,
            vec![
                "actions",
                "action_inputs",
                "action_host_steps",
                "sync_categories_scoped"
            ]
        );
        Ok(())
    }

    #[test]
    fn a_module_without_the_features_export_implements_none() -> Result<()> {
        let interface = module(ABI_3)?;
        assert_eq!(interface.features_export, None);
        assert!(interface.features()?.is_empty());
        Ok(())
    }

    #[test]
    fn a_features_export_that_is_not_a_constant_is_rejected() {
        let computed = module(
            r#"
            (global $g (mut i32) (i32.const 1))
            (func (export "ito_features") (result i32) global.get $g)
            "#,
        );
        assert!(computed.is_err());
        let sum = module(
            r#"(func (export "ito_features") (result i32) i32.const 1 i32.const 2 i32.add)"#,
        );
        assert!(sum.is_err());
    }

    #[test]
    fn a_features_export_must_be_a_defined_nullary_i32_function() -> Result<()> {
        let wrong_type = module(r#"(func (export "ito_features") (result i64) i64.const 1)"#);
        assert!(wrong_type.is_err());
        let parameter =
            module(r#"(func (export "ito_features") (param i32) (result i32) i32.const 1)"#);
        assert!(parameter.is_err());
        let imported =
            module(r#"(import "env" "f" (func (result i32))) (export "ito_features" (func 0))"#);
        assert!(imported.is_err());
        Ok(())
    }

    #[test]
    fn a_feature_bit_with_no_name_is_refused() -> Result<()> {
        let interface = module(r#"(func (export "ito_features") (result i32) i32.const 256)"#)?;
        assert!(interface.features().is_err());
        Ok(())
    }

    #[test]
    fn the_clock_import_is_provided_and_others_in_its_module_are_not() -> Result<()> {
        let bytes = wasm(ITO_19)?;
        let interface = WasmInterface::inspect(&bytes, Some(3))?;
        assert_eq!(interface.import_names(), vec!["ito:core/clock.now_v1"]);

        let other = wasm(&format!(
            r#"(import "ito:core/clock" "now_v2" (func (result i64))) {ABI_3}"#
        ))?;
        let error = WasmInterface::inspect(&other, None)
            .err()
            .map(|e| e.to_string());
        assert!(
            error
                .as_deref()
                .is_some_and(|message| message.contains("ito:core/clock.now_v2"))
        );
        Ok(())
    }

    #[test]
    fn a_module_built_before_ito_1_9_reads_as_before() -> Result<()> {
        let bytes = wasm(ABI_3)?;
        let interface = WasmInterface::inspect(&bytes, Some(3))?;
        assert!(interface.features()?.is_empty());
        assert_eq!(interface.import_names(), vec!["ito:core/net.fetch_v2"]);
        require_min_app_version("1.5.0", &interface.import_names(), &[])?;
        // Nothing here needs 1.9, so the version text is not even read.
        require_min_app_version("not a version", &interface.import_names(), &[])?;
        Ok(())
    }

    #[test]
    fn the_clock_import_needs_a_manifest_for_ito_1_9() {
        let imports = vec!["ito:core/clock.now_v1".to_string()];
        for old in ["1.8.0", "1.8.9", "1.0", "0.9.9", "1.8.0-beta"] {
            let error = require_min_app_version(old, &imports, &[])
                .err()
                .map(|e| e.to_string());
            assert!(
                error.is_some_and(|message| message.contains("at least 1.9.0")),
                "{old}"
            );
        }
        for new in ["1.9.0", "1.9", "1.9.1", "1.10.0", "2.0.0", "1.9.0-beta"] {
            assert!(require_min_app_version(new, &imports, &[]).is_ok(), "{new}");
        }
    }

    #[test]
    fn nonzero_features_need_a_manifest_for_ito_1_9() {
        assert!(require_min_app_version("1.8.0", &[], &["pages"]).is_err());
        assert!(require_min_app_version("1.9.0", &[], &["pages"]).is_ok());
        assert!(require_min_app_version("1.8.0", &[], &[]).is_ok());
    }

    #[test]
    fn a_version_that_needs_checking_but_is_not_one_is_refused() {
        let imports = vec!["ito:core/clock.now_v1".to_string()];
        for bad in ["", "latest", "1.x", "1..0"] {
            assert!(
                require_min_app_version(bad, &imports, &[]).is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn only_the_clock_module_counts_as_the_clock() {
        let imports = vec![
            "ito:core/clockwork.now_v1".to_string(),
            "ito:core/net.fetch_v2".to_string(),
        ];
        assert!(require_min_app_version("1.5.0", &imports, &[]).is_ok());
    }
}
