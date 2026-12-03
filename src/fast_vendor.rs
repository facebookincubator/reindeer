/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

mod cargo_checksum;
mod fingerprint;
mod limit_reader;
mod materialization;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::io::ErrorKind;
use std::io::Read as _;
use std::num::NonZero;
use std::panic;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::thread;

use anyhow::Context;
use anyhow::bail;
use cargo::sources::GitSource;
use cargo::sources::source::Source;
use cargo::util::cache_lock::CacheLockMode;
use cargo::workspace::Package;
use cargo::workspace::PackageId;
use cargo::workspace::SourceId;
use sha2::Digest as _;

use crate::Args;
use crate::Paths;
use crate::cargo::run_cargo;
use crate::config::Config;
use crate::config::VendorConfig;
use crate::fast_vendor::fingerprint::vendor_dir_matches_expected_source;
use crate::fast_vendor::materialization::Materialization;
use crate::fast_vendor::materialization::materialize_expected_crate;
use crate::generate_lockfile::generate_lockfile;
use crate::gitignore::Gitignore;
use crate::gitignore::load_gitignore;
use crate::remap::RemapConfig;
use crate::remap::RemapSource;
use crate::remap::generate_vendor_config;

const SYNTHESIZED_BUILD_RS: &[u8] = b"fn main() {}\n";

struct ExpectedCrate {
    dst_name: String,
    dst: PathBuf,
    pkg_cksum: Option<String>,
    materialization: Materialization,
}

struct PendingCrate {
    pkg_id: PackageId,
    dst_name: String,
    dst: PathBuf,
    pkg_cksum: Option<String>,
    materialization: PendingMaterialization,
}

enum PendingMaterialization {
    RegistryArchive { archive: PathBuf },
    LoadFromPackageSet,
}

fn package_ids_to_materialize(resolve: &cargo::resolver::Resolve) -> Vec<PackageId> {
    resolve
        .iter()
        .filter(|pkg_id| !pkg_id.source_id().is_path())
        .collect()
}

pub(crate) fn cargo_vendor(
    config: &Config,
    no_delete: bool,
    #[cfg(fbcode_build)] audit_sec: bool,
    #[cfg(fbcode_build)] no_fetch: bool,
    args: &Args,
    paths: &Paths,
    locked: bool,
) -> anyhow::Result<()> {
    let vendordir = Path::new("vendor"); // relative to third_party_dir
    let full_vendor_dir = paths.third_party_dir.join("vendor");

    if locked && !paths.lockfile_path.is_file() {
        bail!(
            "locked vendoring requires {}; run `reindeer vendor` without `--locked` to create it",
            paths.lockfile_path.display(),
        );
    }

    match &config.vendor {
        VendorConfig::Off => {
            unreachable!(
                "VendorConfig::Off is only ever set during `reindeer buckify`, not `reindeer vendor`"
            );
        }
        VendorConfig::LocalRegistry => {
            let mut cmdline = vec![
                "local-registry",
                "-s",
                paths.lockfile_path.to_str().unwrap(),
                full_vendor_dir.to_str().unwrap(),
                "--git",
            ];
            if no_delete {
                cmdline.push("--no-delete");
            }
            log::info!("Running cargo {:?}", cmdline);
            let _ = run_cargo(config, Some(&paths.cargo_home), None, args, &cmdline)?;
            let mut remap = RemapConfig::default();
            remap.sources.insert(
                "crates-io".to_owned(),
                RemapSource {
                    registry: Some("sparse+https://index.crates.io/".to_owned()),
                    replace_with: Some("local-registry".to_owned()),
                    ..RemapSource::default()
                },
            );
            remap.sources.insert(
                "local-registry".to_owned(),
                RemapSource {
                    local_registry: Some(vendordir.to_owned()),
                    ..RemapSource::default()
                },
            );
            let config_toml = toml::to_string(&remap).context("failed to serialize config.toml")?;
            fs::write(paths.cargo_home.join("config.toml"), config_toml)?;
            assert!(is_vendored(config, paths)?);
        }
        VendorConfig::Source(source_config) => {
            log::info!("Running fast vendor (library mode)");
            let gitignore = load_gitignore(paths, source_config)?;
            fast_vendor(config, no_delete, args, paths, &gitignore, locked)?;
            assert!(is_vendored(config, paths)?);
        }
    }

    #[cfg(fbcode_build)]
    {
        if audit_sec {
            crate::audit_sec::audit_sec(paths, no_fetch).context("doing audit_sec")?;
        }
    }

    Ok(())
}

pub(crate) fn is_vendored(config: &Config, paths: &Paths) -> anyhow::Result<bool> {
    // .cargo/config.toml is Cargo's preferred name for the config, but .cargo/config
    // is the older name so it takes priority if present.
    let mut cargo_config_path = paths.cargo_home.join("config");
    let result = match fs::read_to_string(&cargo_config_path) {
        Ok(content) => Ok(content),
        Err(err) if err.kind() == ErrorKind::NotFound => {
            cargo_config_path = paths.cargo_home.join("config.toml");
            match fs::read_to_string(&cargo_config_path) {
                Ok(content) => Ok(content),
                Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
                Err(err) => Err(err),
            }
        }
        Err(err) => Err(err),
    };

    let content = result.with_context(|| {
        format!(
            "Failed to read cargo config {}",
            cargo_config_path.display(),
        )
    })?;

    let remap_config: RemapConfig = toml::from_str(&content)
        .context(format!("Failed to parse {}", cargo_config_path.display()))?;

    let source_name = match config.vendor {
        VendorConfig::LocalRegistry => "local-registry",
        VendorConfig::Source(_) => "vendored-sources",
        _ => return Ok(false),
    };
    match remap_config.sources.get(source_name) {
        Some(source) => match config.vendor {
            VendorConfig::LocalRegistry => Ok(source.local_registry.is_some()),
            VendorConfig::Source(_) | VendorConfig::Off => Ok(source.directory.is_some()),
        },
        None => Ok(false),
    }
}

/// Vendor crates using cargo-as-a-library, with parallel archive extraction.
///
/// This replaces the `cargo vendor` subprocess call with direct API usage,
/// enabling parallel extraction of `.crate` archives via `thread::scope`.
/// The result is a populated `vendor/` directory and a `.cargo/config.toml`
/// with source replacement entries.
fn fast_vendor(
    config: &Config,
    no_delete: bool,
    args: &Args,
    paths: &Paths,
    gitignore: &Gitignore,
    locked: bool,
) -> anyhow::Result<()> {
    let vendor_dir = paths.third_party_dir.join("vendor");
    let cargo_config_path = paths.cargo_home.join("config.toml");

    let (gctx, resolve) = generate_lockfile(config, args, paths, locked)?;

    let original_package_ids = package_ids_to_materialize(&resolve);

    fs::create_dir_all(&vendor_dir)?;

    // Collect existing top-level entries for cleanup (unless --no-delete).
    let mut to_remove: BTreeSet<PathBuf> = if no_delete {
        BTreeSet::new()
    } else {
        collect_vendor_cleanup_entries(&vendor_dir)?
    };

    let mut pending_crates = Vec::new();
    let mut package_load_ids = Vec::new();
    let mut destinations = BTreeMap::new();
    let mut sources: BTreeSet<SourceId> = BTreeSet::new();
    let mut prepared_crates = 0usize;

    if let n @ 1.. = original_package_ids.len() {
        eprintln!("Preparing expected contents for {n} vendored crates...");
    }

    // Finding a cached registry archive involves hashing it, so look them all
    // up in parallel. Errors are reported in order in the loop below.
    let registry_checksums = original_package_ids
        .iter()
        .map(|&pkg_id| {
            let pkg_cksum = resolve.checksums().get(&pkg_id).cloned().flatten();
            (
                pkg_id,
                pkg_cksum.filter(|_| pkg_id.source_id().is_registry()),
            )
        })
        .collect::<Vec<_>>();
    let mut cached_registry_archives =
        parallel_map(&registry_checksums, |(pkg_id, pkg_cksum)| match pkg_cksum {
            Some(pkg_cksum) => find_cached_registry_archive(&paths.cargo_home, *pkg_id, pkg_cksum),
            None => Ok(None),
        })
        .into_iter();

    for pkg_id in original_package_ids.iter().copied() {
        let cached_registry_archive = cached_registry_archives
            .next()
            .expect("should have looked up every package");
        if pkg_id.source_id().is_git() {
            eprintln!("Preparing git crate {pkg_id}...");
        }
        let dst_name = format!("{}-{}", pkg_id.name(), pkg_id.version());
        if let Some(previous) = destinations.insert(dst_name.clone(), pkg_id) {
            bail!(
                "multiple packages resolve to vendored directory `{}`: {} and {}",
                dst_name,
                previous,
                pkg_id,
            );
        }
        let dst = vendor_dir.join(&dst_name);
        remove_expected_vendor_entries_from_cleanup(
            config,
            &mut to_remove,
            &vendor_dir,
            &dst,
            pkg_id.name().as_str(),
        );
        sources.insert(pkg_id.source_id());

        let pkg_cksum = resolve.checksums().get(&pkg_id).and_then(|c| c.clone());

        let materialization = if pkg_id.source_id().is_registry() {
            pkg_cksum.as_deref().with_context(|| {
                format!("missing lockfile checksum for registry package {pkg_id}")
            })?;
            if let Some(archive) = cached_registry_archive? {
                PendingMaterialization::RegistryArchive { archive }
            } else {
                package_load_ids.push(pkg_id);
                PendingMaterialization::LoadFromPackageSet
            }
        } else {
            if pkg_id.source_id().is_git() && pkg_id.source_id().precise_git_fragment().is_none() {
                bail!("git package {pkg_id} is not locked to a precise revision");
            }
            package_load_ids.push(pkg_id);
            PendingMaterialization::LoadFromPackageSet
        };

        pending_crates.push(PendingCrate {
            pkg_id,
            dst_name,
            dst,
            pkg_cksum,
            materialization,
        });
        prepared_crates += 1;
        if prepared_crates == original_package_ids.len() || prepared_crates.is_multiple_of(250) {
            eprintln!(
                "Prepared {prepared_crates}/{} expected crate contents...",
                original_package_ids.len(),
            );
        }
    }

    // Generate .cargo/config.toml with source replacements before mutating the
    // vendor tree so serialization failures are caught early.
    let vendor_config = generate_vendor_config(&sources)?;

    let total = pending_crates.len();
    if total > 0 {
        eprintln!("Checking {total} vendored crates...");
    }

    // Crates from cached registry archives already have known expected
    // contents. Compare them with the vendor directory in the background while
    // Cargo loads the other crates on this thread. This only reads. The vendor
    // directory is not modified until everything has loaded successfully.
    let is_archive_crate = pending_crates
        .iter()
        .map(|pending| {
            matches!(
                pending.materialization,
                PendingMaterialization::RegistryArchive { .. },
            )
        })
        .collect::<Vec<_>>();
    let archive_crates = pending_crates
        .iter()
        .filter_map(|pending| match &pending.materialization {
            PendingMaterialization::RegistryArchive { archive } => Some(ExpectedCrate {
                dst_name: pending.dst_name.clone(),
                dst: pending.dst.clone(),
                pkg_cksum: pending.pkg_cksum.clone(),
                materialization: Materialization::RegistryArchive {
                    archive: archive.clone(),
                },
            }),
            PendingMaterialization::LoadFromPackageSet => None,
        })
        .collect::<Vec<_>>();
    let (archive_crate_matches, expected_crates) = thread::scope(|scope| {
        let archive_crate_matches = scope.spawn(|| {
            parallel_map(&archive_crates, |expected| {
                vendor_dir_matches_expected_source(config, expected, gitignore)
                    .with_context(|| format!("failed to vendor {}", expected.dst_name))
            })
        });
        let expected_crates = load_expected_crates(&gctx, paths, pending_crates, &package_load_ids);
        let archive_crate_matches = archive_crate_matches
            .join()
            .unwrap_or_else(|err| panic::resume_unwind(err));
        (archive_crate_matches, expected_crates)
    });
    let expected_crates = expected_crates?;
    let mut archive_crate_matches = archive_crate_matches.into_iter();
    let known_matches = is_archive_crate
        .into_iter()
        .map(|is_archive_crate| {
            is_archive_crate
                .then(|| {
                    archive_crate_matches
                        .next()
                        .expect("should have compared every archive crate")
                })
                .transpose()
        })
        .collect::<anyhow::Result<Vec<_>>>()
        .context(PARTIAL_UPDATE_HELP)?;

    // Compare the remaining crates in parallel and replace only mismatches.
    let crates = expected_crates
        .into_iter()
        .zip(known_matches)
        .collect::<Vec<_>>();
    let progress = AtomicUsize::new(0);
    let process_result = parallel_map(&crates, |(expected, known_match)| {
        process_expected_crate(config, expected, *known_match, gitignore)
            .with_context(|| format!("failed to vendor {}", expected.dst_name))?;
        let completed = progress.fetch_add(1, Ordering::Relaxed) + 1;
        if completed == total || completed.is_multiple_of(250) {
            eprintln!("Checked {completed}/{total} vendored crates...");
        }
        Ok(())
    })
    .into_iter()
    .collect::<anyhow::Result<()>>();
    process_result.context(PARTIAL_UPDATE_HELP)?;

    // Remove stale vendor entries left behind by prior runs or by drift in the
    // top-level vendor directory.
    for stale in &to_remove {
        remove_existing_path(stale)?;
    }

    fs::create_dir_all(&paths.cargo_home)?;
    write_regular_file_if_changed(&cargo_config_path, vendor_config.as_bytes())
        .with_context(|| format!("failed to write {}", cargo_config_path.display()))?;

    Ok(())
}

const PARTIAL_UPDATE_HELP: &str = "fast vendoring failed; if the vendor tree was partially updated, run `sl revert third-party/rust/vendor third-party/rust/.cargo/config.toml`, then `sl purge --cwd \"$FBSOURCE\" --all third-party/rust/vendor`, then retry `fbcode/common/rust/tools/reindeer/vendor --fast`";

/// Expected contents of each pending crate, loading the packages that are not
/// in a cached registry archive.
fn load_expected_crates(
    gctx: &cargo::GlobalContext,
    paths: &Paths,
    pending_crates: Vec<PendingCrate>,
    package_load_ids: &[PackageId],
) -> anyhow::Result<Vec<ExpectedCrate>> {
    let original_package_set = if package_load_ids.is_empty() {
        None
    } else {
        let source_ids_to_load = package_load_ids
            .iter()
            .map(|pkg_id| pkg_id.source_id())
            .collect::<BTreeSet<_>>();
        eprintln!(
            "Preparing {} external source(s) for {} git or missing-cache crate(s)...",
            source_ids_to_load.len(),
            package_load_ids.len(),
        );

        let original_source_config = cargo::sources::SourceConfigMap::empty(gctx)?;
        let mut original_source_map = cargo::sources::source::SourceMap::new();
        {
            let _lock = gctx.acquire_package_cache_lock(CacheLockMode::DownloadExclusive)?;
            for (index, source_id) in source_ids_to_load.iter().copied().enumerate() {
                let source: Box<dyn Source> = if source_id.is_git() {
                    eprintln!("Fetching git source {source_id}...");
                    let git_source = GitSource::new(source_id, gctx)
                        .with_context(|| format!("failed to load original source {source_id}"))?;
                    git_source
                        .read_packages()
                        .with_context(|| format!("failed to fetch original source {source_id}"))?;
                    Box::new(git_source)
                } else {
                    original_source_config
                        .load(source_id)
                        .with_context(|| format!("failed to load original source {source_id}"))?
                };
                original_source_map.insert(source);
                let completed = index + 1;
                if completed == source_ids_to_load.len() || completed.is_multiple_of(10) {
                    eprintln!(
                        "Prepared {completed}/{} external sources...",
                        source_ids_to_load.len(),
                    );
                }
            }
        }

        let package_set =
            cargo::workspace::PackageSet::new(package_load_ids, original_source_map, gctx)?;
        eprintln!(
            "Downloading/materializing {} git or missing-cache crate(s)...",
            package_load_ids.len(),
        );
        package_set
            .get_many(package_load_ids.iter().copied())
            .context("failed to download original packages")?;
        Some(package_set)
    };

    let mut expected_crates = Vec::new();
    for pending in pending_crates {
        let materialization = match pending.materialization {
            PendingMaterialization::RegistryArchive { archive } => {
                Materialization::RegistryArchive { archive }
            }
            PendingMaterialization::LoadFromPackageSet => {
                let package_set = original_package_set
                    .as_ref()
                    .expect("package set should be loaded when crates need it");
                let original_pkg = package_set
                    .get_one(pending.pkg_id)
                    .context("failed to fetch original package")?;
                if pending.pkg_id.source_id().is_registry() {
                    let pkg_cksum = pending.pkg_cksum.as_deref().with_context(|| {
                        format!(
                            "missing lockfile checksum for registry package {}",
                            pending.pkg_id
                        )
                    })?;
                    let archive = find_cached_registry_archive(
                        &paths.cargo_home,
                        pending.pkg_id,
                        pkg_cksum,
                    )?
                    .with_context(|| {
                        format!(
                            "missing cached registry archive for {} after Cargo package load",
                            pending.pkg_id,
                        )
                    })?;
                    Materialization::RegistryArchive { archive }
                } else {
                    let src_root = original_pkg.root().to_path_buf();
                    let file_paths = cargo::sources::PathSource::new(
                        original_pkg.root(),
                        pending.pkg_id.source_id(),
                        gctx,
                    )
                    .list_files(original_pkg)?
                    .into_iter()
                    .map(|entry| entry.into_path_buf())
                    .collect::<Vec<_>>();
                    let normalized_cargo_toml = if pending.pkg_id.source_id().is_git() {
                        Some(prepare_git_cargo_toml_for_vendor(
                            original_pkg,
                            &file_paths,
                            &src_root,
                            gctx,
                        )?)
                    } else {
                        None
                    };

                    Materialization::CopyFiles {
                        src_root,
                        file_paths,
                        normalized_cargo_toml,
                    }
                }
            }
        };
        expected_crates.push(ExpectedCrate {
            dst_name: pending.dst_name,
            dst: pending.dst,
            pkg_cksum: pending.pkg_cksum,
            materialization,
        });
    }

    Ok(expected_crates)
}

/// Apply `f` to every item on multiple threads. Threads take the next item
/// when they finish one, so a few large items do not hold up a fixed share of
/// the rest. Returns results in the same order as `items`.
fn parallel_map<T, R>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R>
where
    T: Sync,
    R: Send,
{
    // The work here is mostly reading files. Beyond a few dozen threads,
    // contention in the kernel grows faster than throughput: checking the
    // fbsource vendor directory with 316 threads instead of 64 took longer and
    // used 7 times the system CPU time.
    const MAX_THREADS: usize = 64;
    let next = AtomicUsize::new(0);
    let threads = thread::available_parallelism()
        .map_or(8, NonZero::get)
        .min(MAX_THREADS)
        .min(items.len())
        .max(1);
    let mut results = thread::scope(|scope| {
        let handles = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut results = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = items.get(i) else {
                            return results;
                        };
                        results.push((i, f(item)));
                    }
                })
            })
            .collect::<Vec<_>>();
        handles
            .into_iter()
            .flat_map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|err| panic::resume_unwind(err))
            })
            .collect::<Vec<_>>()
    });
    results.sort_by_key(|(i, _)| *i);
    results.into_iter().map(|(_, result)| result).collect()
}

fn path_file_type_no_follow(path: &Path) -> anyhow::Result<Option<fs::FileType>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata.file_type())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("failed to stat {}", path.display())),
    }
}

fn file_sha256(path: &Path) -> anyhow::Result<String> {
    let mut file =
        fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut hasher = sha2::Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let len = file
            .read(&mut buffer)
            .with_context(|| format!("failed to read {}", path.display()))?;
        if len == 0 {
            break;
        }
        hasher.update(&buffer[..len]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn bytes_sha256(bytes: &[u8]) -> String {
    hex::encode(sha2::Sha256::digest(bytes))
}

fn remove_existing_path(path: &Path) -> anyhow::Result<()> {
    let Some(file_type) = path_file_type_no_follow(path)? else {
        return Ok(());
    };
    if file_type.is_dir() {
        fs::remove_dir_all(path)
            .with_context(|| format!("failed to remove stale vendor dir {}", path.display()))?;
    } else {
        fs::remove_file(path)
            .with_context(|| format!("failed to remove stale vendor file {}", path.display()))?;
    }
    Ok(())
}

fn prepare_regular_file_target(path: &Path) -> anyhow::Result<()> {
    let Some(file_type) = path_file_type_no_follow(path)? else {
        return Ok(());
    };
    if file_type.is_file() {
        return Ok(());
    }
    remove_existing_path(path)
}

fn write_regular_file(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    prepare_regular_file_target(path)?;
    fs::write(path, contents).with_context(|| format!("failed to write {}", path.display()))
}

fn write_regular_file_if_changed(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    if path_file_type_no_follow(path)?.is_some_and(|file_type| file_type.is_file())
        && fs::read(path).with_context(|| format!("failed to read {}", path.display()))? == contents
    {
        return Ok(());
    }
    write_regular_file(path, contents)
}

fn collect_vendor_cleanup_entries(vendor_dir: &Path) -> anyhow::Result<BTreeSet<PathBuf>> {
    if !vendor_dir.exists() {
        return Ok(BTreeSet::new());
    }

    fs::read_dir(vendor_dir)?
        .map(|entry| {
            let entry = entry?;
            Ok(entry.path())
        })
        .collect::<Result<BTreeSet<_>, io::Error>>()
        .map_err(anyhow::Error::from)
        .with_context(|| format!("failed to read {}", vendor_dir.display()))
}

fn remove_expected_vendor_entries_from_cleanup(
    config: &Config,
    to_remove: &mut BTreeSet<PathBuf>,
    vendor_dir: &Path,
    source_dir: &Path,
    package_name: &str,
) {
    to_remove.remove(source_dir);
    if config.buck.split {
        to_remove.remove(&vendor_dir.join(package_name));
    }
}

fn find_cached_registry_archive(
    cargo_home: &Path,
    pkg_id: PackageId,
    expected_checksum: &str,
) -> anyhow::Result<Option<PathBuf>> {
    find_cached_registry_archive_by_tarball(cargo_home, &pkg_id.tarball_name(), expected_checksum)
}

pub(crate) fn find_cached_registry_archive_by_tarball(
    cargo_home: &Path,
    tarball_name: &str,
    expected_checksum: &str,
) -> anyhow::Result<Option<PathBuf>> {
    let cache_dir = cargo_home.join("registry").join("cache");
    let entries = match fs::read_dir(&cache_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to read {}", cache_dir.display()));
        }
    };

    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let archive = entry.path().join(tarball_name);
        let Some(file_type) = path_file_type_no_follow(&archive)? else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }

        match file_sha256(&archive) {
            Ok(actual) if actual == expected_checksum => return Ok(Some(archive)),
            Ok(_) => continue,
            Err(err) => return Err(err),
        }
    }

    Ok(None)
}

fn is_split_buck_file(config: &Config, relative: &Path) -> bool {
    config.buck.split && *relative == *config.buck.file_name
}

/// Replace the vendored crate if it does not match its expected contents.
/// `known_match` is the result of comparing them, if already done.
fn process_expected_crate(
    config: &Config,
    expected: &ExpectedCrate,
    known_match: Option<bool>,
    gitignore: &Gitignore,
) -> anyhow::Result<()> {
    let matches = match known_match {
        Some(matches) => matches,
        None => vendor_dir_matches_expected_source(config, expected, gitignore)?,
    };
    if matches {
        return Ok(());
    }

    remove_existing_path(&expected.dst)?;
    materialize_expected_crate(config, expected, &expected.dst, gitignore)?;
    Ok(())
}

fn materialization_excluded(
    config: &Config,
    package_dir: &Path,
    relative: &Path,
    gitignore: &Gitignore,
) -> bool {
    relative.file_name() == Some(OsStr::new(&*config.buck.file_name))
        || relative == ".cargo-checksum.json"
        || relative.components().any(|component| {
            // Exclude VCS bookkeeping files anywhere in the package. Cargo's own
            // helper only checks the package root, but fbsource does not track
            // these files in vendored third-party trees, so treating them as source
            // would make clean checkouts fail the fast no-op comparison.
            matches!(
                component.as_os_str().to_str(),
                Some(".gitattributes" | ".gitignore" | ".git" | ".hg" | ".cargo-ok")
            )
        })
        || gitignore.is_ignored(&package_dir.join(relative), false)
}

fn prepare_git_cargo_toml_for_vendor(
    pkg: &Package,
    file_paths: &[PathBuf],
    src_root: &Path,
    gctx: &cargo::GlobalContext,
) -> anyhow::Result<String> {
    let packaged_files = file_paths
        .iter()
        .map(|path| {
            path.strip_prefix(src_root)
                .with_context(|| format!("{} is not under {}", path.display(), src_root.display()))
                .map(Path::to_path_buf)
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let vendored_pkg = prepare_package_for_vendor(pkg, &packaged_files, gctx)?;
    vendored_pkg
        .manifest()
        .to_normalized_contents()
        .context("failed to render prepared Cargo.toml")
}

fn prepare_package_for_vendor(
    pkg: &Package,
    packaged_files: &[PathBuf],
    gctx: &cargo::GlobalContext,
) -> cargo::CargoResult<Package> {
    let contents = pkg.manifest().contents();
    let document = pkg.manifest().document();
    let original_toml = {
        let mut manifest = pkg.manifest().normalized_toml().clone();
        {
            let package = manifest
                .package
                .as_mut()
                .expect("vendored manifests must have packages");
            if let Some(custom_build_scripts) =
                package.normalized_build().expect("previously normalized")
            {
                let mut included_scripts = Vec::new();
                for script in custom_build_scripts {
                    let path = normalize_manifest_path(Path::new(script));
                    if packaged_files.contains(&path) {
                        let path = path
                            .into_os_string()
                            .into_string()
                            .map_err(|_err| anyhow::format_err!("non-UTF8 `package.build`"))?;
                        included_scripts
                            .push(cargo::workspace::parser::normalize_path_string_sep(path));
                    } else {
                        gctx.shell().warn(format!(
                            "ignoring `package.build` entry `{}` as it is not included in the published package",
                            path.display()
                        ))?;
                    }
                }
                package.build = Some(match included_scripts.len() {
                    0 => toml::Value::Boolean(false).try_into()?,
                    1 => toml::Value::String(included_scripts[0].clone()).try_into()?,
                    _ => toml::Value::Array(
                        included_scripts
                            .into_iter()
                            .map(toml::Value::String)
                            .collect(),
                    )
                    .try_into()?,
                });
            }
        }

        manifest.lib = if let Some(target) = &manifest.lib {
            cargo::workspace::parser::prepare_target_for_publish(
                target,
                Some(packaged_files),
                "library",
                gctx,
            )?
        } else {
            None
        };
        manifest.bin = cargo::workspace::parser::prepare_targets_for_publish(
            manifest.bin.as_ref(),
            Some(packaged_files),
            "binary",
            gctx,
        )?;
        manifest.example = cargo::workspace::parser::prepare_targets_for_publish(
            manifest.example.as_ref(),
            Some(packaged_files),
            "example",
            gctx,
        )?;
        manifest.test = cargo::workspace::parser::prepare_targets_for_publish(
            manifest.test.as_ref(),
            Some(packaged_files),
            "test",
            gctx,
        )?;
        manifest.bench = cargo::workspace::parser::prepare_targets_for_publish(
            manifest.bench.as_ref(),
            Some(packaged_files),
            "benchmark",
            gctx,
        )?;

        manifest
    };
    let normalized_toml = original_toml.clone();
    let features = pkg.manifest().unstable_features().clone();
    let workspace_config = pkg.manifest().workspace_config().clone();
    let source_id = pkg.package_id().source_id();
    let mut warnings = Default::default();
    let mut errors = Default::default();
    let manifest = cargo::workspace::parser::to_real_manifest(
        contents.map(str::to_owned),
        document.cloned(),
        original_toml,
        normalized_toml,
        features,
        workspace_config,
        source_id,
        pkg.manifest_path(),
        pkg.manifest().is_embedded(),
        gctx,
        &mut warnings,
        &mut errors,
    )?;
    Ok(Package::new(manifest, pkg.manifest_path()))
}

fn normalize_manifest_path(path: &Path) -> PathBuf {
    let mut components = path.components().peekable();
    let mut normalized = if let Some(component @ Component::Prefix(..)) = components.peek().cloned()
    {
        components.next();
        PathBuf::from(component.as_os_str())
    } else {
        PathBuf::new()
    };

    for component in components {
        match component {
            Component::Prefix(..) => unreachable!(),
            Component::RootDir => normalized.push(Component::RootDir),
            Component::CurDir => {}
            Component::ParentDir => {
                if normalized.ends_with(Component::ParentDir) {
                    normalized.push(Component::ParentDir);
                } else {
                    let popped = normalized.pop();
                    if !popped && !normalized.has_root() {
                        normalized.push(Component::ParentDir);
                    }
                }
            }
            Component::Normal(component) => normalized.push(component),
        }
    }

    normalized
}

/// Extract crate name from a versioned directory
fn extract_crate_name(dir_name: &str) -> &str {
    let dot_pos = dir_name.find('.').unwrap_or(dir_name.len());
    match dir_name[..dot_pos].rfind('-') {
        Some(i) => &dir_name[..i],
        None => dir_name,
    }
}

/// Delete vendored directories for crates not in the `vendored` list (extern_crates).
/// Crates not in the vendored set are expected to be resolved by external Buck
/// targets, so their vendored sources are unnecessary.
pub(crate) fn cleanup_extern_crates(config: &Config, paths: &Paths) -> anyhow::Result<()> {
    let Some(extern_config) = &config.extern_crates else {
        log::info!("No extern_crates configured, nothing to clean up");
        return Ok(());
    };

    let vendor_path = paths.third_party_dir.join("vendor");
    if !vendor_path.try_exists()? {
        log::info!("No vendor directory found at {}", vendor_path.display());
        return Ok(());
    }

    let mut removed = 0;
    for entry in fs::read_dir(&vendor_path)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let dir_name = entry.file_name();
        let dir_name = dir_name.to_string_lossy();
        let crate_name = extract_crate_name(&dir_name);

        if !extern_config.vendored.contains(crate_name) {
            let path = entry.path();
            log::info!("Removing non-vendored crate dir: {}", path.display());
            fs::remove_dir_all(&path)
                .with_context(|| format!("failed to remove {}", path.display()))?;
            removed += 1;
        }
    }

    log::info!("Removed {} non-vendored crate directories", removed);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::Path;

    use cargo::resolver::Resolve;
    use cargo::resolver::ResolveVersion;
    use cargo::util::Graph;
    use cargo::util::data_structures::HashMap;
    use cargo::workspace::PackageId;
    use cargo::workspace::SourceId;

    use crate::config::Config;
    use crate::fast_vendor::collect_vendor_cleanup_entries;
    use crate::fast_vendor::extract_crate_name;
    use crate::fast_vendor::file_sha256;
    use crate::fast_vendor::find_cached_registry_archive_by_tarball;
    use crate::fast_vendor::is_split_buck_file;
    use crate::fast_vendor::package_ids_to_materialize;
    use crate::fast_vendor::remove_expected_vendor_entries_from_cleanup;
    use crate::generate_lockfile::locked_vendor_materialization_resolve;

    fn registry_package_id(name: &str, version: &str) -> PackageId {
        let source_id = SourceId::from_url("registry+https://github.com/rust-lang/crates.io-index")
            .expect("registry source should parse");
        PackageId::try_new(name, version, source_id).expect("package ID should parse")
    }

    fn path_package_id(name: &str, version: &str, path: &Path) -> PackageId {
        let source_id = SourceId::for_path(path).expect("path source should parse");
        PackageId::try_new(name, version, source_id).expect("package ID should parse")
    }

    fn resolve_with_checksums(
        packages: impl IntoIterator<Item = (PackageId, Option<&'static str>)>,
    ) -> Resolve {
        let mut graph = Graph::new();
        let mut checksums = HashMap::default();
        for (pkg_id, checksum) in packages {
            graph.add(pkg_id);
            checksums.insert(pkg_id, checksum.map(str::to_owned));
        }
        Resolve::new(
            graph,
            Default::default(),
            Default::default(),
            checksums,
            Default::default(),
            Vec::new(),
            ResolveVersion::V4,
            Default::default(),
        )
    }

    #[test]
    fn test_extract_crate_name() {
        assert_eq!(extract_crate_name("serde-1.0.228"), "serde");
        assert_eq!(extract_crate_name("aes-gcm-siv-0.11.1"), "aes-gcm-siv");
        assert_eq!(extract_crate_name("asn1-rs-derive-0.6.0"), "asn1-rs-derive");
        assert_eq!(
            extract_crate_name("curve25519-dalek-derive-0.1.0"),
            "curve25519-dalek-derive"
        );
        assert_eq!(extract_crate_name("ed25519-dalek-2.2.0"), "ed25519-dalek");
        assert_eq!(extract_crate_name("base64-url-2.0.2"), "base64-url");
        assert_eq!(extract_crate_name("lz4-sys-1.11.1+lz4-1.10.0"), "lz4-sys");
        assert_eq!(extract_crate_name("x86_64-0.15.2"), "x86_64");
        assert_eq!(extract_crate_name("aarch64-0.1.0"), "aarch64");
        assert_eq!(extract_crate_name("base64-0.22.1"), "base64");
        assert_eq!(extract_crate_name("sha2-0.10.9"), "sha2");
        assert_eq!(extract_crate_name("sha3-0.10.8"), "sha3");
        assert_eq!(extract_crate_name("p256-0.13.2"), "p256");
        assert_eq!(extract_crate_name("p384-0.13.1"), "p384");
        assert_eq!(extract_crate_name("h2-0.4.13"), "h2");
        assert_eq!(extract_crate_name("md-5-0.10.6"), "md-5");
        assert_eq!(extract_crate_name("blake3-1.8.2"), "blake3");
        assert_eq!(extract_crate_name("adler32-1.2.0"), "adler32");
        assert_eq!(extract_crate_name("anymap3-1.0.1"), "anymap3");
        assert_eq!(extract_crate_name("akd-0.12.0-pre.11"), "akd");
        assert_eq!(extract_crate_name("sha2-0.11.0-pre.4"), "sha2");
    }

    #[test]
    fn test_materialization_uses_selected_resolve() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = path_package_id("workspace", "0.1.0", dir.path());
        let fresh_pkg = registry_package_id("selected", "1.0.0");
        let locked_pkg = registry_package_id("locked", "1.0.0");

        let fresh_resolve =
            resolve_with_checksums([(root, None), (fresh_pkg, Some("fresh-checksum"))]);
        assert_eq!(
            package_ids_to_materialize(&fresh_resolve),
            vec![fresh_pkg],
            "unlocked vendoring should materialize exactly the deterministic resolve it selected"
        );

        let validation_resolve =
            resolve_with_checksums([(root, None), (locked_pkg, Some("validation-checksum"))]);
        let lockfile_resolve =
            resolve_with_checksums([(root, None), (locked_pkg, Some("lockfile-checksum"))]);
        let selected_resolve = locked_vendor_materialization_resolve(
            validation_resolve,
            lockfile_resolve,
            Path::new("Cargo.lock"),
        )
        .expect("matching package sets should validate");

        assert_eq!(
            package_ids_to_materialize(&selected_resolve),
            vec![locked_pkg],
            "locked vendoring should materialize the lockfile resolve, not the validation resolve"
        );
        assert_eq!(
            selected_resolve
                .checksums()
                .get(&locked_pkg)
                .and_then(Clone::clone)
                .as_deref(),
            Some("lockfile-checksum"),
            "locked vendoring should preserve lockfile materialization metadata"
        );
    }

    #[test]
    fn test_write_regular_file_replaces_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(".cargo-config");
        fs::create_dir(&path).unwrap();

        super::write_regular_file(&path, b"[source]\n").unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[source]\n",
            "write_regular_file should replace preexisting directories"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_write_regular_file_replaces_symlink() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("target");
        let path = dir.path().join(".cargo-config");
        fs::write(&target, b"old").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();

        super::write_regular_file(&path, b"[source]\n").unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[source]\n",
            "write_regular_file should replace preexisting symlinks"
        );
        assert!(
            fs::symlink_metadata(&path).unwrap().file_type().is_file(),
            "repaired path should be a regular file"
        );
    }

    #[test]
    fn test_is_split_buck_file_matches_only_root_configured_name() {
        let config = Config::split_for_test();
        assert!(is_split_buck_file(&config, Path::new("BUCK")));
        assert!(!is_split_buck_file(&config, Path::new("src/BUCK")));
        assert!(!is_split_buck_file(&config, Path::new("BUCK.v2")));

        let config = Config::default_for_test();
        assert!(!is_split_buck_file(&config, Path::new("BUCK")));
    }

    #[test]
    fn test_find_cached_registry_archive_uses_matching_crate_archive() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cargo_home = dir.path();
        let cache_a = cargo_home.join("registry/cache/index-a");
        let cache_b = cargo_home.join("registry/cache/index-b");
        fs::create_dir_all(&cache_a).unwrap();
        fs::create_dir_all(&cache_b).unwrap();

        let tarball_name = "example-0.1.0.crate";
        fs::write(cache_a.join(tarball_name), b"wrong archive").unwrap();
        let archive = cache_b.join(tarball_name);
        fs::write(&archive, b"right archive").unwrap();
        let checksum = file_sha256(&archive).unwrap();

        assert_eq!(
            find_cached_registry_archive_by_tarball(cargo_home, tarball_name, &checksum).unwrap(),
            Some(archive),
            "the cache lookup should select the archive matching the lockfile checksum"
        );
    }

    #[test]
    fn test_find_cached_registry_archive_treats_checksum_mismatch_as_miss() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = dir.path().join("registry/cache/index");
        fs::create_dir_all(&cache).unwrap();

        let tarball_name = "example-0.1.0.crate";
        fs::write(cache.join(tarball_name), b"wrong archive").unwrap();

        assert!(
            find_cached_registry_archive_by_tarball(dir.path(), tarball_name, "expected-checksum")
                .unwrap()
                .is_none(),
            "checksum mismatches should fall back to Cargo package loading"
        );
    }

    #[test]
    fn test_find_cached_registry_archive_returns_none_when_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("registry/cache/index")).unwrap();

        assert!(
            find_cached_registry_archive_by_tarball(dir.path(), "missing-0.1.0.crate", "checksum",)
                .unwrap()
                .is_none(),
            "missing cached archives should fall back to Cargo package loading"
        );
    }

    #[test]
    fn test_collect_vendor_cleanup_entries_removes_old_stamp_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let vendor_dir = dir.path();
        fs::write(vendor_dir.join(".junk"), b"crumbs").unwrap();
        fs::create_dir(vendor_dir.join("sourdough-1.0.0")).unwrap();

        let expected =
            BTreeSet::from([vendor_dir.join(".junk"), vendor_dir.join("sourdough-1.0.0")]);
        assert_eq!(
            collect_vendor_cleanup_entries(vendor_dir).unwrap(),
            expected,
            "repair cleanup should remove hidden junk",
        );
    }

    #[test]
    fn test_collect_vendor_cleanup_entries_removes_invalid_bookkeeping_dirs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let vendor_dir = dir.path();
        fs::create_dir(vendor_dir.join(".reindeer-vendor-stamp")).unwrap();
        fs::create_dir(vendor_dir.join(".reindeer-vendor-stamps")).unwrap();
        fs::write(vendor_dir.join(".junk"), b"crumbs").unwrap();

        let expected = BTreeSet::from([
            vendor_dir.join(".junk"),
            vendor_dir.join(".reindeer-vendor-stamp"),
            vendor_dir.join(".reindeer-vendor-stamps"),
        ]);
        assert_eq!(
            collect_vendor_cleanup_entries(vendor_dir).unwrap(),
            expected,
            "old bookkeeping directories should be removed as stale entries"
        );
    }

    #[test]
    fn test_remove_expected_vendor_entries_from_cleanup_preserves_split_buck_package() {
        let config = Config::split_for_test();
        let dir = tempfile::tempdir().expect("tempdir");
        let vendor_dir = dir.path();
        let source_dir = vendor_dir.join("example-0.1.0");
        let split_buck_dir = vendor_dir.join("example");
        let stale_dir = vendor_dir.join("stale-0.1.0");
        let mut to_remove = BTreeSet::from([
            source_dir.clone(),
            split_buck_dir.clone(),
            stale_dir.clone(),
        ]);

        remove_expected_vendor_entries_from_cleanup(
            &config,
            &mut to_remove,
            vendor_dir,
            &source_dir,
            "example",
        );

        assert_eq!(
            to_remove,
            BTreeSet::from([stale_dir]),
            "current source and split BUCK package dirs should survive cleanup"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_collect_vendor_cleanup_entries_removes_invalid_bookkeeping_symlink() {
        let dir = tempfile::tempdir().expect("tempdir");
        let vendor_dir = dir.path();
        let target = vendor_dir.join("outside");
        fs::write(&target, b"crumbs").unwrap();
        std::os::unix::fs::symlink(&target, vendor_dir.join(".reindeer-vendor-stamp")).unwrap();

        let expected = BTreeSet::from([
            vendor_dir.join(".reindeer-vendor-stamp"),
            vendor_dir.join("outside"),
        ]);
        assert_eq!(
            collect_vendor_cleanup_entries(vendor_dir).unwrap(),
            expected,
            "old bookkeeping symlinks should be treated as drift and removed"
        );
    }
}
