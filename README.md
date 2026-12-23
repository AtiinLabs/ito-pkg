# ito-pkg

A CLI tool for developing, packaging, and hosting plugins for the Ito application.

## Installation

```bash
rustup target add wasm32-unknown-unknown
cargo install --locked --git https://github.com/AtiinLabs/ito-pkg
```

For a complete scaffold, test, and install walkthrough, start with the [Ito Plugin Docs](https://atiinlabs.github.io/ito-rs/).

## Usage

### 1. Create a New Plugin

Scaffold a new plugin project. Supported types are `manga`, `anime`, and `novel`.

```bash
ito-pkg new <plugin-name> --type <type>
# Or use the short flag
ito-pkg new <plugin-name> -t <type>
```

Example:
```bash
ito-pkg new my-manga-source -t manga
```

This creates a new directory with:
- `Cargo.toml`: Configured for `cdylib` compilation and pinned to ito-rs 0.11.0 (ABI 3).
- `Cargo.lock`: Generated with `cargo generate-lockfile`, because `pack` builds with `--locked`.
- `manifest.json`: Plugin metadata with a minimum Ito version of `1.7.0`.
- `src/lib.rs`: Starter code implementing the provider trait.

### 2. Develop Your Plugin

Navigate to your plugin directory and implement the required trait methods in `src/lib.rs`.

To give your plugin an icon, place an optional `icon.png` in the project root.

To show a line under your plugin's name in Ito's plugin lists, add an optional `summary` to
`manifest.json`, such as `"summary": "Comics and manga server"`. It must be one line of at most
80 characters with no leading or trailing spaces; `pack` and `verify` refuse anything else.
`repo` copies it into the index. Ito shows it as written and doesn't translate it.

If a site change breaks every older release of your plugin, add an optional
`"oldest_working_version": "2.4.4"` to `manifest.json`. It must be a dotted number
not above `version`. `repo` and `pack-compatible` never serve versions below it. It isn't copied into the index.

### 3. Package the Plugin

Compile your plugin to WebAssembly and bundle it into an `.ito` file.

```bash
ito-pkg pack [--path <dir>] [--expect-abi <n>]
```

The build runs `cargo build --locked`, so it fails instead of re-resolving a stale or missing
`Cargo.lock` (`ito-pkg new` generates one; commit it). With `--expect-abi <n>` (or
`ITO_EXPECTED_ABI=<n>`, where an empty value counts as unset), `pack` fails unless the compiled
module is built for ABI `n`.

Output:
- The compiled `cdylib` Wasm artifact at the path reported by Cargo. `pack` honors workspace build directories, `CARGO_TARGET_DIR`, and `[lib] name`.
- `<name>.ito`: The distributable package containing the Wasm binary, manifest, and an icon if provided.

`pack` reads the compiled module and records in the packaged manifest (not in your
`manifest.json`) what Ito needs to know before running it:

- `abi`: the ABI version the plugin was built for (its `ito_abi_version` export; 1 for plugins
  built before the export existed).
- `kinds`: the media kinds the plugin serves (`manga`, `anime`, `novel`), from its
  `ito_supported_kinds` export, which ABI 2 and later plugins must have. `type` stays your primary kind
  when it is one of them and becomes the first otherwise; older plugins serve their `type` alone.
- `imports`: every host function the plugin imports, as `module.name`.
- `sdk`: the ito-rs version from `Cargo.lock`.

It refuses a module that imports functions no Ito host provides, a module with a start section
(code that would run at instantiation, outside any export), and an ABI 2 or later module that
names no known kind. The repository index carries the same fields, so Ito can refuse a plugin it
can't run before downloading it.

### 4. Verify a Package

Check the contents and validity of an `.ito` file: the manifest, that `main.wasm` imports only
functions Ito hosts provide, and that the manifest's `abi`, `kinds`, `type` and `imports` match
the module. Unlike older versions, `verify` fails when the manifest has no `abi` or `imports`.

```bash
ito-pkg verify <path-to-ito-file> [--expect-abi <n>]
```

With `--expect-abi <n>` (or `ITO_EXPECTED_ABI=<n>`), `verify` also fails unless `main.wasm` is
built for ABI `n`.

### 5. Create a Local Repository

Organize multiple `.ito` files into a static repository structure that the Ito app can consume.

```bash
# Create a folder for your built plugins
mkdir plugins
mv *.ito plugins/

# Build the repository
ito-pkg repo --input plugins --output public --url "http://localhost:8080" [--legacy-app-version <x.y.z>]
```

`--input` may hold several versions of one plugin id (`<id>-v<version>.ito`). `repo` writes one
package per id, sorted by id, with a `versions` list of every served version, newest first (left out
when only one is served). Ito installs the newest version it can run. The top-level `version`,
`min_app_version`, `download_url` and `sha256` are what older apps, which ignore `versions`,
install: the newest version, or with `--legacy-app-version` the newest whose `min_app_version`
is not above it. If there is none, it is the newest of those with the lowest `min_app_version`. Versions compare numerically (`2.10.0` is above `2.9.0`). Two files with the
same id and version are an error. Versions older than the newest version's `oldest_working_version`
are not served.

This generates:
- `public/index.json`: Repository index.
- `public/index.min.json`: Minified index.
- `public/packages/`: Directory containing `.ito` files.
- `public/icons/`: Directory containing extracted icons.

`repo` refuses any package whose manifest has no `abi`, so a package that was not built by
`ito-pkg pack` can't reach the index.

### 6. Keep Older Versions Available

```bash
ito-pkg pack-compatible --plugins plugins --output packages --oldest-app-version 1.7.0 [--expect-abi <n>] [--prune] [--dry-run]
```

For each directory in `--plugins` with a `Cargo.toml` and `manifest.json`, this finds in git history
(first-parent, so the repository must not be a shallow clone) the older versions that some Ito
from `--oldest-app-version` up still needs, builds each in a temporary `git worktree`, and
writes `<id>-v<version>.ito` to `--output`. It doesn't build the current versions; run `pack` for
those. A version is needed when its `min_app_version` is below that of every newer version
kept so far; the search ends once a kept version runs on `--oldest-app-version`. Versions below
`oldest_working_version` are skipped, and a file already in `--output` for that id and version is
not rebuilt. With `--prune`, every other `.ito` file in `--output` is deleted, so a cached directory
holds only what is still needed. If an old version fails to build, the command fails and names it; set
`oldest_working_version` to stop serving it. `--dry-run` prints `<id> <version> <min app version> <commit>`
per version and builds nothing.

Put the `.ito` files from `--output` next to the current ones and run `repo`.

### 7. Serve the Repository

Host your repository locally for testing.

```bash
ito-pkg serve --path public --port 8080
```

Add `http://localhost:8080/index.json` to the Ito app to install your plugins.
