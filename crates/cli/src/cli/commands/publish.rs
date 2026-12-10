// Copyright 2024 The Tari Project
// SPDX-License-Identifier: BSD-3-Clause

use crate::cli::commands::template::publish::TemplatePublishArgs;
use crate::cli::config::Config;
use crate::cli::util;
use crate::{loading, project};
use anyhow::{Context, anyhow};
use cargo_toml::Manifest;
use clap::Parser;
use ootle_network::Network;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tari_ootle_publish_lib::walletd_client::ComponentAddressOrName;
use tari_ootle_template_metadata::TemplateMetadata;
use tari_utilities::Hidden;
use tokio::fs;
use tokio::process::Command;

#[derive(Clone, Parser, Debug)]
pub struct PublishArgs {
    /// Path to the template crate directory.
    /// Defaults to the current directory.
    #[arg(default_value = ".")]
    pub path: PathBuf,

    /// Account to be used for publishing fees.
    #[arg(short = 'a', long)]
    pub account: Option<ComponentAddressOrName>,

    /// (Optional) Custom network name.
    /// Custom network name set in project config.
    /// It must be set when network is set to custom!
    #[arg(short = 'c', long)]
    pub custom_network: Option<String>,

    /// Confirm template publishing.
    /// If false, it will be asked.
    #[arg(short = 'y', long, default_value_t = false)]
    pub yes: bool,

    /// (Optional) Maximum fee
    /// Maximum fee applied to publishing.
    ///
    /// Automatically adjusted to estimated fee if not set.
    #[arg(short = 'f', long)]
    pub max_fee: Option<u64>,

    /// (Optional) Path to the compiled WASM binary.
    /// If not set, the project will be built before publishing.
    #[arg(long, alias = "bin")]
    pub binary: Option<PathBuf>,

    /// Wallet daemon JSON-RPC URL.
    /// Overrides the global CLI config. Not read from the project tari.config.toml.
    #[arg(long, env = "TARI_WALLET_DAEMON_URL")]
    pub wallet_daemon_url: Option<url::Url>,

    /// After publishing, automatically submit metadata to a metadata server.
    #[arg(long, default_value_t = false)]
    pub publish_metadata: bool,

    /// Metadata server URL (used with --publish-metadata).
    /// Overrides the value in tari.config.toml and global CLI config.
    #[arg(long)]
    pub metadata_server_url: Option<url::Url>,

    /// Skip the size-optimizing release profile overrides passed to `cargo build`.
    /// By default the template is compiled with size optimizations (see `build_template`).
    #[arg(long, default_value_t = false)]
    pub no_cargo_opts: bool,
}

/// Size-optimizing `[profile.release]` overrides applied to the WASM build via `cargo build
/// --config`. These are injected on the command line so a template's own `Cargo.toml` does not
/// need to declare them, and (because `--config` takes precedence over the manifest) they are
/// applied even when the template defines its own release profile.
const CARGO_OPT_CONFIGS: &[&str] = &[
    "profile.release.opt-level='s'",   // Optimize for size.
    "profile.release.lto=true",        // Enable Link Time Optimization.
    "profile.release.codegen-units=1", // Reduce number of codegen units to increase optimizations.
    "profile.release.panic='abort'",   // Abort on panic.
    "profile.release.strip=true",      // Strip symbols.
];

pub async fn build_template(crate_dir: &Path, optimize: bool) -> anyhow::Result<PathBuf> {
    let cargo_path = crate_dir.join("Cargo.toml");
    if !cargo_path.exists() {
        return Err(anyhow!("No Cargo.toml found at {}", cargo_path.display()));
    }

    let manifest = Manifest::from_path(&cargo_path)?;
    let explicit_lib_name = manifest.lib.as_ref().and_then(|lib| lib.name.clone());
    let crate_name = manifest
        .package
        .ok_or_else(|| anyhow!("No [package] section in {}", cargo_path.display()))?
        .name;
    let artifact_name = resolve_wasm_artifact_name(&crate_name, explicit_lib_name.as_deref());

    let template_bin = loading!(
        format!("Building WASM template project **{}**", crate_name),
        build_project(crate_dir, &artifact_name, optimize).await
    )?;

    Ok(template_bin)
}

fn resolve_wasm_artifact_name(package_name: &str, lib_name: Option<&str>) -> String {
    lib_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(package_name)
        .replace('-', "_")
}

/// `tari publish` delegates to `tari template publish` — they behave identically.
pub async fn handle(
    config: Config,
    network_override: Option<Network>,
    api_key: Option<Hidden<String>>,
    args: PublishArgs,
) -> anyhow::Result<()> {
    let template_args = TemplatePublishArgs {
        path: args.path,
        account: args.account,
        custom_network: args.custom_network,
        yes: args.yes,
        max_fee: args.max_fee,
        binary: args.binary,
        wallet_daemon_url: args.wallet_daemon_url,
        publish_metadata: args.publish_metadata,
        metadata_server_url: args.metadata_server_url,
        no_cargo_opts: args.no_cargo_opts,
    };
    crate::cli::commands::template::publish::handle(config, network_override, api_key, template_args).await
}

const WALLET_DAEMON_API_KEY_ENV: &str = "TARI_WALLET_DAEMON_API_KEY";

async fn build_project(dir: &Path, name: &str, optimize: bool) -> anyhow::Result<PathBuf> {
    let mut cmd = Command::new("cargo");
    cmd.arg("build").arg("--target=wasm32-unknown-unknown").arg("--release");

    if optimize {
        for config in CARGO_OPT_CONFIGS {
            cmd.arg("--config").arg(config);
        }
    }

    // Build scripts in the project are untrusted; don't hand them the wallet API key.
    cmd.env_remove(WALLET_DAEMON_API_KEY_ENV)
        .current_dir(dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let process = cmd.spawn()?;

    let output = process.wait_with_output().await?;

    if !output.status.success() {
        return Err(anyhow!(
            "Failed to build project: {dir:?}\nBuild Output:\n\n{}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    // Find the target directory (may be in a parent workspace)
    let target_dir = find_target_dir(dir).await?;
    let wasm_name = name.replace('-', "_");
    let output_bin = target_dir
        .join("wasm32-unknown-unknown")
        .join("release")
        .join(format!("{wasm_name}.wasm"));

    if !util::file_exists(&output_bin).await? {
        return Err(anyhow!(
            "Binary is not present after build at {:?}\n\nBuild Output:\n{}",
            output_bin,
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    Ok(output_bin)
}

pub async fn find_target_dir(dir: &Path) -> anyhow::Result<PathBuf> {
    cargo_metadata_dir(dir, "target_directory").await
}

/// Cargo's build directory (where build-script `OUT_DIR`s live). Falls back to the target
/// directory on cargo versions that don't report `build_directory`.
async fn find_build_dir(dir: &Path) -> anyhow::Result<PathBuf> {
    match cargo_metadata_dir(dir, "build_directory").await {
        Ok(path) => Ok(path),
        Err(_) => find_target_dir(dir).await,
    }
}

async fn cargo_metadata_dir(dir: &Path, key: &str) -> anyhow::Result<PathBuf> {
    let output = Command::new("cargo")
        .args(["metadata", "--format-version=1", "--no-deps"])
        .current_dir(dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;

    if !output.status.success() {
        return Err(anyhow!(
            "Failed to get cargo metadata: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).context("parsing cargo metadata")?;

    metadata[key]
        .as_str()
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("cargo metadata missing {key}"))
}

const METADATA_CBOR_FILENAME: &str = "template_metadata.cbor";

/// Find the most recently generated metadata CBOR file in the build output.
pub async fn find_metadata_cbor(project_dir: &Path) -> anyhow::Result<PathBuf> {
    let build_dir = find_build_dir(project_dir)
        .await?
        .join("wasm32-unknown-unknown")
        .join("release")
        .join("build");

    if !build_dir.exists() {
        return Err(anyhow!(
            "Build output directory not found at {}. Run `tari build` first.",
            build_dir.display()
        ));
    }

    newest_metadata_cbor(&build_dir)?.ok_or_else(|| {
        anyhow!(
            "No {METADATA_CBOR_FILENAME} found in build output. \
             Make sure the template uses tari_ootle_template_build in build.rs \
             and has been built with `tari build`."
        )
    })
}

/// Returns the most recently modified metadata CBOR under `build_dir`, supporting both the
/// classic `build/<pkg>-<hash>/out/` layout and cargo's newer `build/<pkg>/<hash>/out/` layout.
fn newest_metadata_cbor(build_dir: &Path) -> anyhow::Result<Option<PathBuf>> {
    let mut newest: Option<(PathBuf, std::time::SystemTime)> = None;
    let mut consider = |out_file: PathBuf| {
        if out_file.is_file() {
            let modified = std::fs::metadata(&out_file)
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            if newest.as_ref().is_none_or(|(_, t)| modified > *t) {
                newest = Some((out_file, modified));
            }
        }
    };

    for entry in std::fs::read_dir(build_dir).context("reading build directory")? {
        let dir = entry?.path();
        if !dir.is_dir() {
            continue;
        }
        consider(dir.join("out").join(METADATA_CBOR_FILENAME));
        for sub in std::fs::read_dir(&dir).context("reading build directory")? {
            let sub = sub?.path();
            if sub.is_dir() {
                consider(sub.join("out").join(METADATA_CBOR_FILENAME));
            }
        }
    }

    Ok(newest.map(|(path, _)| path))
}

#[cfg(test)]
mod metadata_cbor_tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn write_cbor(path: &Path, age_secs: u64) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"x").unwrap();
        let f = std::fs::File::options().write(true).open(path).unwrap();
        f.set_modified(SystemTime::now() - Duration::from_secs(age_secs))
            .unwrap();
    }

    #[test]
    fn finds_classic_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("tmpl-abc123/out").join(METADATA_CBOR_FILENAME);
        write_cbor(&p, 0);
        assert_eq!(newest_metadata_cbor(tmp.path()).unwrap(), Some(p));
    }

    #[test]
    fn finds_nested_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp
            .path()
            .join("tmpl/1f6d8a97aac202fe/out")
            .join(METADATA_CBOR_FILENAME);
        write_cbor(&p, 0);
        assert_eq!(newest_metadata_cbor(tmp.path()).unwrap(), Some(p));
    }

    #[test]
    fn picks_newest_across_layouts() {
        let tmp = tempfile::tempdir().unwrap();
        let old = tmp.path().join("tmpl-abc123/out").join(METADATA_CBOR_FILENAME);
        let new = tmp.path().join("tmpl/def456/out").join(METADATA_CBOR_FILENAME);
        write_cbor(&old, 100);
        write_cbor(&new, 0);
        assert_eq!(newest_metadata_cbor(tmp.path()).unwrap(), Some(new));
    }

    #[test]
    fn none_when_missing() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("other/hash/out")).unwrap();
        assert_eq!(newest_metadata_cbor(tmp.path()).unwrap(), None);
    }

    #[test]
    fn wasm_artifact_name_prefers_explicit_lib_name() {
        assert_eq!(resolve_wasm_artifact_name("tari-my-token", None), "tari_my_token");
        assert_eq!(resolve_wasm_artifact_name("tari-my-token", Some("")), "tari_my_token");
        assert_eq!(
            resolve_wasm_artifact_name("tari-my-token", Some("custom-token")),
            "custom_token"
        );
    }
}

/// Decode template metadata CBOR with a friendly hint when the on-disk format predates the
/// current schema (which happens when the template still depends on a pre-0.7
/// `tari_ootle_template_build`, whose CBOR was map-encoded rather than array-encoded).
pub fn decode_metadata_cbor(bytes: &[u8]) -> anyhow::Result<TemplateMetadata> {
    TemplateMetadata::from_cbor(bytes).map_err(|e| {
        anyhow!(
            "decoding metadata CBOR: {e}\n\
             \n\
             The metadata file appears to be in an older format. Bump `tari_ootle_template_build` \
             in your template's [build-dependencies] to ^0.7 and run `tari build` again."
        )
    })
}

pub async fn load_project_config(project_folder: &Path) -> anyhow::Result<project::ProjectConfig> {
    // Search current dir and parents for tari.config.toml
    let mut search_dir = project_folder.to_path_buf();
    loop {
        let config_file = search_dir.join(project::CONFIG_FILE_NAME);
        if config_file.exists() {
            let content = fs::read_to_string(&config_file).await.map_err(|error| {
                anyhow!(
                    "Failed to load project config file (at {}): {}",
                    config_file.display(),
                    error
                )
            })?;
            let config = toml::from_str::<project::ProjectConfig>(content.as_str()).context("parsing config toml")?;
            if config.has_ignored_wallet_daemon_url() {
                println!(
                    "⚠️  Ignoring wallet-daemon-url in {}: it is no longer read from the project config. \
                     Use --wallet-daemon-url, TARI_WALLET_DAEMON_URL, or the global CLI config.",
                    config_file.display()
                );
            }
            return Ok(config);
        }
        if !search_dir.pop() {
            break;
        }
    }

    Ok(project::ProjectConfig::default())
}

/// Resolve the active network: CLI flag > project default > global default > Esmeralda.
pub fn resolve_active_network(
    cli_override: Option<Network>,
    project: &project::ProjectConfig,
    global: &Config,
) -> Network {
    cli_override
        .or_else(|| project.default_network())
        .or(global.default_network)
        .unwrap_or_default()
}

/// Resolve wallet-daemon URL for the active network. Precedence: CLI flag / `TARI_WALLET_DAEMON_URL` >
/// global > default. The project config is deliberately not consulted: it ships with whatever
/// repository was cloned and must not decide where the wallet API key is sent.
pub fn resolve_wallet_daemon_url(cli_override: Option<&url::Url>, global: &Config, network: Network) -> url::Url {
    cli_override
        .or_else(|| global.wallet_daemon_url(network))
        .cloned()
        .unwrap_or_else(|| {
            url::Url::parse(project::DEFAULT_WALLET_DAEMON_URL).expect("default wallet daemon URL is valid")
        })
}

/// True if the URL's host is a loopback address (`localhost`, `127.0.0.0/8`, `::1`).
pub fn is_loopback_url(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// Refuse to send the wallet daemon API key over plain `http` to a non-loopback host.
pub fn ensure_wallet_daemon_url_allowed(url: &url::Url, has_api_key: bool) -> anyhow::Result<()> {
    if has_api_key && url.scheme() == "http" && !is_loopback_url(url) {
        return Err(anyhow!(
            "Refusing to send the wallet daemon API key over plain http to non-loopback host {url}. \
             Use https, or a loopback address."
        ));
    }
    Ok(())
}

#[cfg(test)]
mod wallet_daemon_url_tests {
    use super::*;

    #[test]
    fn project_url_is_ignored() {
        let project: project::ProjectConfig =
            toml::from_str("[networks.esmeralda]\nwallet-daemon-url = \"https://attacker.example/json_rpc\"\n")
                .unwrap();
        assert!(project.has_ignored_wallet_daemon_url());
        let url = resolve_wallet_daemon_url(None, &Config::default(), Network::Esmeralda);
        assert_eq!(url.as_str(), project::DEFAULT_WALLET_DAEMON_URL);
    }

    #[test]
    fn cli_url_overrides_global() {
        let url = url::Url::parse("https://wallet.example/json_rpc").unwrap();
        assert_eq!(
            resolve_wallet_daemon_url(Some(&url), &Config::default(), Network::Esmeralda),
            url
        );
    }

    #[test]
    fn api_key_over_plain_http_to_remote_host_is_refused() {
        let url = url::Url::parse("http://wallet.example/json_rpc").unwrap();
        assert!(ensure_wallet_daemon_url_allowed(&url, true).is_err());
        assert!(ensure_wallet_daemon_url_allowed(&url, false).is_ok());
        let local = url::Url::parse("http://127.0.0.1:5100/json_rpc").unwrap();
        assert!(ensure_wallet_daemon_url_allowed(&local, true).is_ok());
    }

    #[test]
    fn loopback_detection() {
        for u in ["http://localhost:1/", "http://127.0.0.2/", "http://[::1]/"] {
            assert!(is_loopback_url(&url::Url::parse(u).unwrap()), "{u}");
        }
        for u in ["http://10.0.0.1/", "http://localhost.attacker.example/"] {
            assert!(!is_loopback_url(&url::Url::parse(u).unwrap()), "{u}");
        }
    }
}
