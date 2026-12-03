/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Interface with Cargo
//!
//! This module defines invocations of `cargo` to either perform actions or
//! get metadata about a crate. It also defines all the types for deserializing from Cargo's
//! JSON output.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::hash_map;
use std::env;
use std::fmt;
use std::fmt::Debug;
use std::fmt::Display;
use std::io::BufRead;
use std::io::BufReader;
use std::iter;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::rc::Rc;
use std::thread;

use anyhow::Context;
use anyhow::bail;
use async_trait::async_trait;
use cargo::resolver::Resolve as CargoResolve;
use cargo::sources::IndexSummary;
use cargo::sources::ReplacedSource;
use cargo::sources::source::MaybePackage;
use cargo::sources::source::QueryKind;
use cargo::sources::source::Source as CargoSource;
use cargo::util::interning::InternedString;
use cargo::workspace::Dependency;
use cargo::workspace::PackageId;
use cargo::workspace::SourceId;
use cargo::workspace::SourceKind;
use cargo::workspace::Summary;
use foldhash::HashMap;
use foldhash::HashSet;
use indoc::indoc;
use semver::VersionReq;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde::de::Unexpected;
use serde::de::Visitor;
use serde_with::As;
use serde_with::DeserializeAs;

use crate::Args;
use crate::Paths;
use crate::config::Config;
use crate::config::VendorConfig;
use crate::lockfile::Lockfile;
use crate::platform::PlatformExpr;

mod deterministic_resolve;

pub(crate) use deterministic_resolve::resolve_ws_deterministically_with_original_sources;

pub fn cargo_get_lockfile_and_metadata(
    config: &Config,
    args: &Args,
    paths: &Paths,
    fast: bool,
) -> anyhow::Result<(Lockfile, Metadata)> {
    if let VendorConfig::Source(_) = config.vendor {
        let lockfile = Lockfile::load(paths)?;
        let metadata = if fast {
            fast_metadata(config, args, paths)?
        } else {
            slow_metadata(config, args, paths)?
        };
        Ok((lockfile, metadata))
    } else if fast {
        bail!("`--fast` currently only works with `vendor = true` in reindeer.toml");
    } else {
        let metadata = slow_metadata(config, args, paths)?;
        // In non-vendored mode, we allow `cargo metadata` to make changes to
        // the lockfile, so load it second.
        let lockfile = Lockfile::load(paths)?;
        Ok((lockfile, metadata))
    }
}

fn slow_metadata(config: &Config, args: &Args, paths: &Paths) -> anyhow::Result<Metadata> {
    let mut cargo_flags = vec![
        "metadata",
        "--format-version",
        "1",
        "--manifest-path",
        paths.manifest_path.to_str().unwrap(),
        "--all-features",
    ];

    let cargo_home = if let VendorConfig::Source(_) = config.vendor {
        // The Cargo.lock should already have been updated by the vendor step.
        // We must not change it during buckify or else we'd be generating Buck
        // targets for not the same crate versions that were put in the vendor
        // directory.
        cargo_flags.extend(["--frozen", "--locked", "--offline"]);

        Some(paths.cargo_home.as_path())
    } else {
        None
    };

    run_cargo_json(config, cargo_home, None, args, &cargo_flags).context("parsing metadata")
}

/// Named flags for [`make_gctx`] so call sites are self-documenting.
pub(crate) struct GctxProperties {
    pub frozen: bool,
    pub locked: bool,
    pub offline: bool,
    pub quiet: bool,
    pub git_fetch_with_cli: bool,
}

/// Build a cargo `GlobalContext` configured for the third-party directory.
///
/// Shared by `fast_metadata` and `fast_vendor` so the cargo-as-a-library setup
/// is consistent across both code paths.
pub(crate) fn make_gctx(
    config: &Config,
    args: &Args,
    paths: &Paths,
    props: GctxProperties,
) -> anyhow::Result<cargo::GlobalContext> {
    let shell = cargo_util_terminal::Shell::new();
    let cwd = paths.third_party_dir.clone();
    let cargo_home = paths.cargo_home.clone();
    let mut gctx = cargo::GlobalContext::new(shell, cwd, cargo_home);

    let mut unstable_flags = Vec::new();
    if config.cargo.bindeps {
        unstable_flags.push("bindeps".to_owned());
    }

    let mut cli_config = Vec::new();
    if props.git_fetch_with_cli {
        cli_config.push("net.git-fetch-with-cli=true".to_owned());
    }
    if let Some(rustc_path) = get_rustc(config, args) {
        let rustc_path = rustc_path
            .to_str()
            .context("Failed to set cargo's build.rustc config")?;
        cli_config.push(format!(
            "build.rustc={}",
            toml::Value::String(rustc_path.to_owned()),
        ));
    }

    let verbose = 0;
    let color = None;
    let target_dir = None;
    gctx.configure(
        verbose,
        props.quiet,
        color,
        props.frozen,
        props.locked,
        props.offline,
        &target_dir,
        &unstable_flags,
        &cli_config,
    )?;

    Ok(gctx)
}

fn fast_metadata(config: &Config, args: &Args, paths: &Paths) -> anyhow::Result<Metadata> {
    let gctx = make_gctx(
        config,
        args,
        paths,
        GctxProperties {
            frozen: true,
            locked: true,
            offline: true,
            quiet: false,
            git_fetch_with_cli: false,
        },
    )?;

    // Load .cargo/config.toml (source replacements).
    let source_config = cargo::sources::SourceConfigMap::new(&gctx)?;

    // Load workspace Cargo.toml.
    let workspace = cargo::workspace::Workspace::new(&paths.manifest_path, &gctx)?;

    // Load workspace Cargo.lock.
    let Some(resolve) = cargo::ops::load_pkg_lockfile(&workspace)? else {
        bail!(indoc! {"
            When using `vendor = true` in reindeer.toml, `reindeer buckify` requires that a
            Cargo.lock already exists. Otherwise buckify might be generating Buck targets
            for not the same crate versions that have been vendored. Run `reindeer vendor`
            first.
        "});
    };

    // The vendor directory is shared by every source, so it cannot tell which
    // source a vendored crate came from. Restrict each source to the packages
    // Cargo.lock attributes to it.
    let mut locked_packages = BTreeMap::<SourceId, LockedPackages>::new();
    for pkg_id in resolve.iter() {
        let locked = locked_packages.entry(pkg_id.source_id()).or_default();
        locked
            .allowed
            .insert((pkg_id.name(), pkg_id.version().clone()));
    }
    for &pkg_id in resolve.unused_patches() {
        let locked = locked_packages.entry(pkg_id.source_id()).or_default();
        locked
            .allowed
            .insert((pkg_id.name(), pkg_id.version().clone()));
        locked.unused_patches.push(pkg_id);
    }

    // Instantiate package sources.
    let mut source_map = Vec::new();
    let mut shared_sources = HashMap::default();
    for (source_id, locked) in locked_packages {
        let source = source_config.load(source_id)?;
        assert_eq!(source.source_id(), source_id);
        let replaced_source_id = source.replaced_source_id();
        let delegate = match shared_sources.entry(replaced_source_id) {
            hash_map::Entry::Vacant(entry) => {
                let source = source_config.load(replaced_source_id)?;
                assert_eq!(source.source_id(), replaced_source_id);
                let rc = Rc::new(SharedDelegate::new(source));
                Rc::clone(entry.insert(rc))
            }
            hash_map::Entry::Occupied(entry) => Rc::clone(entry.get()),
        };
        source_map.push(LockfileSource {
            inner: ReplacedSource::new(
                source_id,
                replaced_source_id,
                Box::new(SharedSource { delegate }),
            ),
            locked,
        });
    }

    // Load packages from each source into package registry.
    let mut registry =
        cargo::workspace::registry::PackageRegistry::new_with_source_config(&gctx, source_config)?;
    for source in source_map {
        registry.add_preloaded(Box::new(source));
    }

    // Resolve dependency graph. This is only to compute features and per-edge
    // dependency details, which Cargo.lock does not record.
    let keep_previous = None;
    let specs = [];
    let register_patches = true;
    let lockfile_resolve = resolve;
    let resolve = cargo::ops::resolve_with_previous(
        &mut registry,
        &workspace,
        &cargo::resolver::CliFeatures::new_all(true),
        cargo::resolver::HasDevUnits::Yes,
        Some(&lockfile_resolve),
        keep_previous,
        &specs,
        register_patches,
    )?;
    check_resolve_matches_lockfile(&lockfile_resolve, &resolve, &paths.lockfile_path)?;

    // Load vendored Cargo.tomls.
    let packages = Vec::from_iter(resolve.iter());
    let package_set = registry.get(&packages)?;
    let package_vec = package_set.get_many(packages.iter().copied())?;

    let mut metadata = Metadata {
        packages: Vec::new(),
        workspace_members: Vec::new(),
        resolve: Resolve {
            root: None,
            nodes: Vec::new(),
        },
    };

    // Convert Cargo data structures to Reindeer data structures.
    let mut package_map = BTreeMap::new();
    for &pkg in &package_vec {
        let pkgid = pkg.package_id();
        package_map.insert(pkgid, pkg);

        // Serialize cargo::workspace::Package and deserialize to our own Manifest struct.
        let serialized = pkg.serialized(gctx.cli_unstable(), workspace.unstable_features());
        let json = serde_json::to_value(serialized).unwrap();
        let manifest = serde_json::from_value(json)
            .with_context(|| format!("failed to deserialize manifest of package {pkgid}"))?;
        metadata.packages.push(manifest);

        if workspace.is_member_id(pkgid) {
            metadata.workspace_members.push(pkgid);
        }
    }

    let mut node_map = BTreeMap::new();
    for member_pkg in workspace.members() {
        build_resolve_graph(
            &mut node_map,
            member_pkg.package_id(),
            &resolve,
            &package_map,
        )?;
    }

    metadata.resolve.nodes.extend(node_map.into_values());
    metadata.resolve.root = workspace
        .current_opt()
        .map(cargo::workspace::Package::package_id);

    Ok(metadata)
}

/// Fail if re-resolving against the vendored sources did not reproduce exactly
/// the packages and dependency edges recorded in Cargo.lock.
fn check_resolve_matches_lockfile(
    lockfile_resolve: &CargoResolve,
    resolve: &CargoResolve,
    lockfile_path: &Path,
) -> anyhow::Result<()> {
    let graph = |resolve: &CargoResolve| -> BTreeSet<(PackageId, Option<PackageId>)> {
        resolve
            .iter()
            .flat_map(|pkg_id| {
                iter::once((pkg_id, None)).chain(
                    resolve
                        .deps(pkg_id)
                        .map(move |(dep_id, _)| (pkg_id, Some(dep_id))),
                )
            })
            .collect()
    };
    let expected = graph(lockfile_resolve);
    let actual = graph(resolve);
    if expected == actual {
        return Ok(());
    }

    const MAX_LINES: usize = 20;
    let display = |pkg_id: PackageId| format!("{} v{}", pkg_id.name(), pkg_id.version());
    let mut differences = expected
        .difference(&actual)
        .map(|entry| ('-', entry))
        .chain(actual.difference(&expected).map(|entry| ('+', entry)))
        .map(|(sign, &(pkg_id, dep_id))| match dep_id {
            Some(dep_id) => format!("  {sign} {} -> {}", display(pkg_id), display(dep_id)),
            None => format!("  {sign} {}", display(pkg_id)),
        });
    let mut message = differences.by_ref().take(MAX_LINES).collect::<Vec<_>>();
    let remaining = differences.count();
    if remaining > 0 {
        message.push(format!("  ... and {remaining} more"));
    }

    bail!(
        "resolving against vendored sources produced a different dependency graph than {} \
         (- in Cargo.lock, + resolved by buckify):\n{}\n\
         Run `reindeer vendor` to bring Cargo.lock and the vendor directory back in sync.",
        lockfile_path.display(),
        message.join("\n"),
    );
}

#[derive(Default)]
struct LockedPackages {
    /// Name and version of every package Cargo.lock attributes to the source.
    allowed: BTreeSet<(InternedString, semver::Version)>,
    /// `[[patch.unused]]` entries from Cargo.lock. Vendoring does not keep
    /// these, so they might not exist in the vendor directory.
    unused_patches: Vec<PackageId>,
}

/// Source that only reports packages that Cargo.lock attributes to it.
///
/// Without this, every source would see all crates in the shared vendor
/// directory: a git `[patch]` source would see the crates.io version of the
/// patched crate. If that does not match the patch's locked version, Cargo
/// unlocks the patch along with everything it depends on, and dependencies
/// with broad version requirements resolve differently than in Cargo.lock.
struct LockfileSource<'gctx> {
    inner: ReplacedSource<'gctx>,
    locked: LockedPackages,
}

#[async_trait(?Send)]
impl<'gctx> CargoSource for LockfileSource<'gctx> {
    fn source_id(&self) -> SourceId {
        self.inner.source_id()
    }

    fn replaced_source_id(&self) -> SourceId {
        self.inner.replaced_source_id()
    }

    fn supports_checksums(&self) -> bool {
        self.inner.supports_checksums()
    }

    fn requires_precise(&self) -> bool {
        self.inner.requires_precise()
    }

    async fn query(
        &self,
        dep: &Dependency,
        kind: QueryKind,
        f: &mut dyn FnMut(IndexSummary),
    ) -> anyhow::Result<()> {
        let mut found = BTreeSet::new();
        self.inner
            .query(dep, kind, &mut |summary| {
                let pkg_id = summary.package_id();
                if self
                    .locked
                    .allowed
                    .contains(&(pkg_id.name(), pkg_id.version().clone()))
                {
                    found.insert(pkg_id);
                    f(summary);
                }
            })
            .await?;

        // Stand in for unused patches that are not vendored, so that Cargo
        // keeps them locked. Nothing depends on them, so they never need a
        // real manifest.
        for &pkg_id in &self.locked.unused_patches {
            if dep.matches_id(pkg_id, cargo::util::VersionReqMatchMode::Default)
                && !found.contains(&pkg_id)
            {
                let features = BTreeMap::new();
                let summary =
                    Summary::new(pkg_id, Vec::new(), &features, None::<InternedString>, None)?;
                f(IndexSummary::Candidate(summary));
            }
        }

        Ok(())
    }

    fn invalidate_cache(&self) {
        self.inner.invalidate_cache();
    }

    fn set_quiet(&mut self, quiet: bool) {
        self.inner.set_quiet(quiet);
    }

    async fn download(&self, pkg_id: PackageId) -> anyhow::Result<MaybePackage> {
        self.inner.download(pkg_id).await
    }

    async fn finish_download(
        &self,
        pkg_id: PackageId,
        contents: Vec<u8>,
    ) -> anyhow::Result<cargo::workspace::Package> {
        self.inner.finish_download(pkg_id, contents).await
    }

    fn fingerprint(&self, pkg: &cargo::workspace::Package) -> anyhow::Result<String> {
        self.inner.fingerprint(pkg)
    }

    fn verify(&self, pkg_id: PackageId) -> anyhow::Result<()> {
        self.inner.verify(pkg_id)
    }

    fn describe(&self) -> String {
        self.inner.describe()
    }

    fn is_replaced(&self) -> bool {
        self.inner.is_replaced()
    }
}

pub struct SharedSource<'gctx> {
    delegate: Rc<SharedDelegate<'gctx>>,
}

struct SharedDelegate<'gctx> {
    source: RefCell<Box<dyn cargo::sources::source::Source + 'gctx>>,
    /// For a directory source, every package in it grouped by name, built on
    /// first query. Cargo's `DirectorySource` answers every query by scanning
    /// all of its packages, which is quadratic over a resolve of a large
    /// vendor directory.
    by_name: Option<RefCell<Option<HashMap<InternedString, Vec<IndexSummary>>>>>,
}

impl<'gctx> SharedDelegate<'gctx> {
    fn new(source: Box<dyn cargo::sources::source::Source + 'gctx>) -> Self {
        let by_name = match source.source_id().kind() {
            SourceKind::Directory => Some(RefCell::new(None)),
            _ => None,
        };
        SharedDelegate {
            source: RefCell::new(source),
            by_name,
        }
    }
}

#[async_trait(?Send)]
impl<'gctx> cargo::sources::source::Source for SharedSource<'gctx> {
    fn source_id(&self) -> cargo::workspace::SourceId {
        self.delegate.source.borrow().source_id()
    }

    fn supports_checksums(&self) -> bool {
        self.delegate.source.borrow().supports_checksums()
    }

    fn requires_precise(&self) -> bool {
        self.delegate.source.borrow().requires_precise()
    }

    #[allow(clippy::await_holding_refcell_ref)]
    async fn query(
        &self,
        dep: &cargo::workspace::Dependency,
        kind: cargo::sources::source::QueryKind,
        f: &mut dyn FnMut(cargo::sources::IndexSummary),
    ) -> anyhow::Result<()> {
        // `DirectorySource` returns all of its packages for an
        // `AlternativeNames` query, and the ones that `dep.matches` for every
        // other kind of query.
        let Some(by_name) = &self.delegate.by_name else {
            return self.delegate.source.borrow().query(dep, kind, f).await;
        };
        if let QueryKind::AlternativeNames = kind {
            return self.delegate.source.borrow().query(dep, kind, f).await;
        }

        if by_name.borrow().is_none() {
            let mut map = HashMap::<InternedString, Vec<IndexSummary>>::default();
            self.delegate
                .source
                .borrow()
                .query(dep, QueryKind::AlternativeNames, &mut |summary| {
                    map.entry(summary.package_id().name())
                        .or_default()
                        .push(summary);
                })
                .await?;
            *by_name.borrow_mut() = Some(map);
        }

        let by_name = by_name.borrow();
        let by_name = by_name.as_ref().expect("should have been populated above");
        for summary in by_name.get(&dep.package_name()).into_iter().flatten() {
            if dep.matches_id(
                summary.package_id(),
                cargo::util::VersionReqMatchMode::Default,
            ) {
                f(summary.clone());
            }
        }
        Ok(())
    }

    fn invalidate_cache(&self) {
        self.delegate.source.borrow().invalidate_cache();
        if let Some(by_name) = &self.delegate.by_name {
            *by_name.borrow_mut() = None;
        }
    }

    fn set_quiet(&mut self, quiet: bool) {
        self.delegate.source.borrow_mut().set_quiet(quiet);
    }

    #[allow(clippy::await_holding_refcell_ref)]
    async fn download(
        &self,
        pkg_id: PackageId,
    ) -> anyhow::Result<cargo::sources::source::MaybePackage> {
        self.delegate.source.borrow().download(pkg_id).await
    }

    #[allow(clippy::await_holding_refcell_ref)]
    async fn finish_download(
        &self,
        pkg_id: PackageId,
        contents: Vec<u8>,
    ) -> anyhow::Result<cargo::workspace::Package> {
        self.delegate
            .source
            .borrow()
            .finish_download(pkg_id, contents)
            .await
    }

    fn fingerprint(&self, pkg: &cargo::workspace::Package) -> anyhow::Result<String> {
        self.delegate.source.borrow().fingerprint(pkg)
    }

    fn verify(&self, pkg: PackageId) -> anyhow::Result<()> {
        self.delegate.source.borrow().verify(pkg)
    }

    fn describe(&self) -> String {
        self.delegate.source.borrow().describe()
    }
}

// From cargo-0.91.0/src/cargo/ops/cargo_output_metadata.rs
fn build_resolve_graph(
    node_map: &mut BTreeMap<PackageId, Node>,
    pkg_id: PackageId,
    resolve: &cargo::resolver::Resolve,
    package_map: &BTreeMap<PackageId, &cargo::workspace::Package>,
) -> anyhow::Result<()> {
    if node_map.contains_key(&pkg_id) {
        return Ok(());
    }

    let normalize_id = |id| -> PackageId { *package_map.get_key_value(&id).unwrap().0 };

    let deps = {
        let mut dep_metadatas = Vec::new();
        let iter = resolve.deps(pkg_id);
        for (dep_id, deps) in iter {
            let mut dep_kinds = Vec::new();

            let targets = package_map[&dep_id].targets();

            // Try to get the extern name for lib, or crate name for bins.
            let extern_name = |target| {
                resolve
                    .extern_crate_name_and_dep_name(pkg_id, dep_id, target)
                    .map(|(ext_crate_name, _)| ext_crate_name)
            };

            let lib_target = targets.iter().find(|t| t.is_lib());

            for dep in deps.iter() {
                if let Some(target) = lib_target {
                    // When we do have a library target, include them in deps if...
                    let included = match dep.artifact() {
                        // it is not an artifact dep at all
                        None => true,
                        // it is also an artifact dep with `{ …, lib = true }`
                        Some(a) if a.is_lib() => true,
                        _ => false,
                    };
                    // TODO(bindeps): Cargo shouldn't have `extern_name` field
                    // if the user is not using -Zbindeps.
                    // Remove this condition ` after -Zbindeps gets stabilized.
                    let extern_name = if dep.artifact().is_some() {
                        Some(extern_name(target)?)
                    } else {
                        None
                    };
                    if included {
                        dep_kinds.push(NodeDepKind {
                            kind: match dep.kind() {
                                cargo::workspace::dependency::DepKind::Normal => DepKind::Normal,
                                cargo::workspace::dependency::DepKind::Development => DepKind::Dev,
                                cargo::workspace::dependency::DepKind::Build => DepKind::Build,
                            },
                            target: dep
                                .platform()
                                .map(|plat| PlatformExpr::parse(&plat.to_string()).unwrap()),
                            extern_name: extern_name.map(|intern| intern.as_str().to_owned()),
                            artifact: None,
                            compile_target: None,
                            bin_name: None,
                        });
                    }
                }

                // No need to proceed if there is no artifact dependency.
                if dep.artifact().is_none() {
                    continue;
                }

                let target_set =
                    match_artifacts_kind_with_targets(dep, targets, pkg_id.name().as_str())?;

                for (kind, target) in target_set {
                    dep_kinds.push(NodeDepKind {
                        kind: match dep.kind() {
                            cargo::workspace::dependency::DepKind::Normal => DepKind::Normal,
                            cargo::workspace::dependency::DepKind::Development => DepKind::Dev,
                            cargo::workspace::dependency::DepKind::Build => DepKind::Build,
                        },
                        target: dep
                            .platform()
                            .map(|plat| PlatformExpr::parse(&plat.to_string()).unwrap()),
                        extern_name: extern_name(target)
                            .ok()
                            .map(|intern| intern.as_str().to_owned()),
                        artifact: Some(match kind.crate_type() {
                            "bin" => ArtifactKind::EveryBin,
                            "staticlib" => ArtifactKind::Staticlib,
                            "cdylib" => ArtifactKind::Cdylib,
                            _ => unimplemented!(),
                        }),
                        compile_target: None,
                        bin_name: target.is_bin().then(|| target.name().to_string()),
                    })
                }
            }

            let pkg_id = normalize_id(dep_id);

            let dep = match (lib_target, dep_kinds.len()) {
                (Some(target), _) => NodeDep {
                    name: Some(extern_name(target)?.as_str().to_owned()),
                    pkg: pkg_id,
                    dep_kinds,
                },
                // No lib target exists but contains artifact deps.
                (None, 1..) => NodeDep {
                    name: None,
                    pkg: pkg_id,
                    dep_kinds,
                },
                // No lib or artifact dep exists.
                // Usually this mean parent depending on non-lib bin crate.
                (None, _) => continue,
            };

            dep_metadatas.push(dep)
        }
        dep_metadatas
    };

    let to_visit: Vec<PackageId> = deps.iter().map(|dep| dep.pkg).collect();
    let node = Node {
        id: normalize_id(pkg_id),
        deps,
    };
    node_map.insert(pkg_id, node);
    for dep_id in to_visit {
        build_resolve_graph(node_map, dep_id, resolve, package_map)?;
    }

    Ok(())
}

// From cargo-0.91.0/src/cargo/core/compiler/artifact.rs
fn match_artifacts_kind_with_targets<'a>(
    artifact_dep: &'a cargo::workspace::Dependency,
    targets: &'a [cargo::workspace::Target],
    parent_package: &str,
) -> anyhow::Result<
    HashSet<(
        &'a cargo::workspace::dependency::ArtifactKind,
        &'a cargo::workspace::Target,
    )>,
> {
    let mut out = HashSet::default();
    let artifact_requirements = artifact_dep.artifact().expect("artifact present");
    for artifact_kind in artifact_requirements.kinds() {
        let mut extend = |kind, filter: &dyn Fn(&&cargo::workspace::Target) -> bool| {
            let mut iter = targets.iter().filter(filter).peekable();
            let found = iter.peek().is_some();
            out.extend(iter::repeat(kind).zip(iter));
            found
        };
        let found = match artifact_kind {
            cargo::workspace::dependency::ArtifactKind::Cdylib => {
                extend(artifact_kind, &|t| t.is_cdylib())
            }
            cargo::workspace::dependency::ArtifactKind::Staticlib => {
                extend(artifact_kind, &|t| t.is_staticlib())
            }
            cargo::workspace::dependency::ArtifactKind::AllBinaries => {
                extend(artifact_kind, &|t| t.is_bin())
            }
            cargo::workspace::dependency::ArtifactKind::SelectedBinary(bin_name) => {
                extend(artifact_kind, &|t| {
                    t.is_bin() && t.name() == bin_name.as_str()
                })
            }
        };
        if !found {
            bail!(
                "dependency `{}` in package `{}` requires a `{}` artifact to be present.",
                artifact_dep.name_in_toml(),
                parent_package,
                artifact_kind
            );
        }
    }
    Ok(out)
}

fn get_rustc(config: &Config, args: &Args) -> Option<PathBuf> {
    // Priority:
    // 1. `--rustc-path` arg.
    // 2. `RUSTC` env.
    // 3. `reindeer.toml` config value.

    if let Some(rustc_path) = args.rustc_path.as_ref() {
        return Some(rustc_path.clone());
    }

    if let Some(rustc_path) = env::var_os("RUSTC") {
        // Any relative RUSTC path in Reindeer's env is meant to be interpreted
        // relative to the directory Reindeer is running in, which is different
        // from the one we are about to invoke Cargo in. Patch up the RUSTC in
        // the env.
        if Path::new(&rustc_path).components().nth(1).is_some() {
            if let Ok(current_dir) = env::current_dir() {
                let rustc_path = current_dir.join(rustc_path);
                return Some(rustc_path);
            }
        }
    }

    if let Some(bin) = config.cargo.rustc.as_ref() {
        return Some(config.config_dir.join(bin));
    }

    None
}

// Run a cargo command
pub(crate) fn run_cargo(
    config: &Config,
    cargo_home: Option<&Path>,
    current_dir: Option<&Path>,
    args: &Args,
    opts: &[&str],
) -> anyhow::Result<String> {
    let mut cmdline: Vec<_> = args
        .cargo_options
        .iter()
        .map(String::as_str)
        .chain(opts.iter().cloned())
        .collect();
    let mut envs = Vec::new();
    if config.cargo.bindeps {
        cmdline.push("-Zbindeps");
        envs.push(("RUSTC_BOOTSTRAP", "1"));
    }

    log::debug!(
        "Running Cargo command {:?} in dir {:?}",
        cmdline,
        current_dir
    );

    let mut cargo_command = if let Some(cargo_path) = args.cargo_path.as_ref() {
        Command::new(cargo_path)
    } else if let Some(bin) = config.cargo.cargo.as_ref() {
        Command::new(config.config_dir.join(bin))
    } else {
        Command::new("cargo")
    };

    if let Some(rustc_path) = get_rustc(config, args) {
        cargo_command.env("RUSTC", rustc_path);
    }

    if let Some(cargo_home) = cargo_home {
        cargo_command.env("CARGO_HOME", cargo_home);
    }

    if let Some(current_dir) = current_dir {
        cargo_command.current_dir(current_dir);
    }

    cargo_command
        .args(&cmdline)
        .envs(envs)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cargo_command
        .spawn()
        .with_context(|| format!("Failed to execute `{:?}`", cargo_command))?;

    let stdout_thr = thread::spawn({
        let stdout = BufReader::new(child.stdout.take().unwrap());
        move || {
            let mut buf = String::new();
            for line in stdout.lines() {
                let line = line.expect("malformed stdout from cargo");
                log::trace!("STDOUT: {}", line);
                buf += &line;
                buf += "\n";
            }
            buf
        }
    });
    let stderr_thr = thread::spawn({
        let stderr = BufReader::new(child.stderr.take().unwrap());
        move || {
            let mut buf = String::new();
            for line in stderr.lines() {
                let line = line.expect("malformed stderr from cargo");
                log::trace!("cargo: {}", line);
                buf += &line;
                buf += "\n";
            }
            buf
        }
    });

    let stdout = stdout_thr.join().expect("stdout thread join failed");
    let stderr = stderr_thr.join().expect("stderr thread join failed");

    if !child.wait()?.success() {
        anyhow::bail!("`{:?}` failed:\n{}", cargo_command, stderr);
    }

    Ok(stdout)
}

// Run a cargo command, assuming it returns a json output of some form.
pub(crate) fn run_cargo_json<T: DeserializeOwned>(
    config: &Config,
    cargo_home: Option<&Path>,
    current_dir: Option<&Path>,
    args: &Args,
    opts: &[&str],
) -> anyhow::Result<T> {
    let json = run_cargo(config, cargo_home, current_dir, args, opts).context("running cargo")?;

    let res = serde_json::from_str::<T>(&json).context("deserializing json")?;

    Ok(res)
}

fn deserialize_default_from_null<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

/// Top-level structure from `cargo metadata`
#[derive(Debug, Deserialize)]
pub struct Metadata {
    #[serde(deserialize_with = "deserialize_default_from_null")]
    pub packages: Vec<Manifest>,
    #[serde(with = "As::<Vec<PackageIdFromSpec>>")]
    pub workspace_members: Vec<PackageId>,
    /// Resolved dependency graph
    pub resolve: Resolve,
}

/// Package manifest
// https://doc.rust-lang.org/cargo/reference/manifest.html#the-package-section
#[derive(Debug, Deserialize)]
pub struct Manifest {
    /// Package name
    pub name: String,
    /// Package version
    pub version: semver::Version,
    /// Canonical ID for package
    #[serde(with = "As::<PackageIdFromSpec>")]
    pub id: PackageId,
    /// SPDX license expression
    pub license: Option<String>,
    /// Path to license
    pub license_file: Option<PathBuf>,
    /// Package description
    pub description: Option<String>,
    /// Source registry for package
    pub source: Source,
    /// Package dependencies (unresolved)
    #[serde(deserialize_with = "deserialize_default_from_null")]
    pub dependencies: Vec<ManifestDep>,
    /// Targets in package
    #[serde(deserialize_with = "deserialize_default_from_null")]
    pub targets: Vec<ManifestTarget>,
    /// The `[features]` section
    pub features: BTreeMap<String, Vec<String>>,
    /// Path to Cargo.toml
    pub manifest_path: PathBuf,
    /// List of authors
    #[serde(deserialize_with = "deserialize_default_from_null")]
    pub authors: Vec<String>,
    /// Path to README file
    pub readme: Option<String>,
    /// Source repository
    pub repository: Option<String>,
    /// Crate's dedicated website that is not just the source repository or docs
    pub homepage: Option<String>,
    /// Default edition for the package (if targets don't have it)
    pub edition: Edition,
    /// Name of a native library that the build script links
    pub links: Option<String>,
    /// Minimum supported rustc version
    pub rust_version: Option<String>,
}

impl Manifest {
    /// Find the target that other packages can depend on. There's supposed to be at most one.
    pub fn dependency_target(&self) -> Option<&ManifestTarget> {
        self.targets
            .iter()
            .find(|tgt| tgt.kind_lib() || tgt.kind_proc_macro())
    }

    /// Return full path to manifest dir (ie, top of package)
    pub fn manifest_dir(&self) -> &Path {
        self.manifest_path.parent().unwrap()
    }
}

impl Eq for Manifest {}
impl PartialEq for Manifest {
    fn eq(&self, other: &Manifest) -> bool {
        self.id.eq(&other.id)
    }
}

impl Ord for Manifest {
    fn cmp(&self, other: &Manifest) -> std::cmp::Ordering {
        self.id.cmp(&other.id)
    }
}

impl PartialOrd for Manifest {
    fn partial_cmp(&self, other: &Manifest) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Display for Manifest {
    fn fmt(&self, fmt: &mut fmt::Formatter) -> fmt::Result {
        write!(fmt, "{}-{}", self.name, self.version)
    }
}

/// Package dependency (unresolved)
#[derive(Debug, Deserialize)]
pub struct ManifestDep {
    /// Dependency name
    pub name: String,
    /// Dependency version requirement
    pub req: VersionReq,
    /// If renamed, local name for dependency
    pub rename: Option<String>,
    /// Dependency kind ("dev", "build" or "normal")
    #[serde(deserialize_with = "deserialize_default_from_null")]
    pub kind: DepKind,
    /// Whether dependency is optional or not
    pub optional: bool,
    /// Whether or not to use default features
    pub uses_default_features: bool,
    /// Set of (additional) features
    #[serde(deserialize_with = "deserialize_default_from_null")]
    pub features: BTreeSet<String>,
    /// An "artifact dependency" for depending on a binary instead of (or in
    /// addition to) a package's library crate
    pub artifact: Option<ArtifactDep>,
    /// Target platform for target-specific dependencies
    pub target: Option<PlatformExpr>,
}

/// Kind of dependency
#[derive(Copy, Clone, Debug, Default, Deserialize, Eq, PartialEq, Hash)]
#[serde(rename_all = "kebab-case")]
pub enum DepKind {
    /// Normal dependency
    #[default]
    Normal,
    /// Dev dependency
    Dev,
    /// Build dependency
    Build,
}

#[derive(Debug, Deserialize)]
pub struct ArtifactDep {
    pub kinds: Vec<ArtifactKind>,
    pub lib: bool,
}

#[derive(Debug, Eq, PartialEq, Hash, Clone)]
pub enum ArtifactKind {
    Bin(String),
    EveryBin,
    Staticlib,
    Cdylib,
}

impl<'de> Deserialize<'de> for ArtifactKind {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ArtifactKindVisitor;

        impl<'de> Visitor<'de> for ArtifactKindVisitor {
            type Value = ArtifactKind;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("artifact kind")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                match value {
                    "bin" => return Ok(ArtifactKind::EveryBin),
                    "staticlib" => return Ok(ArtifactKind::Staticlib),
                    "cdylib" => return Ok(ArtifactKind::Cdylib),
                    _ => {}
                }
                if let Some(specific_bin) = value.strip_prefix("bin:") {
                    return Ok(ArtifactKind::Bin(specific_bin.to_owned()));
                }
                Err(serde::de::Error::invalid_value(
                    Unexpected::Str(value),
                    &self,
                ))
            }
        }

        deserializer.deserialize_str(ArtifactKindVisitor)
    }
}

/// Package build target
#[derive(Debug, Deserialize, PartialEq)]
pub struct ManifestTarget {
    /// Name of target (crate name)
    pub name: String,
    /// Kind of build(s?) target is for
    #[serde(deserialize_with = "deserialize_default_from_null")]
    pub kind: BTreeSet<TargetKind>,
    /// Crate types generate by target
    #[serde(deserialize_with = "deserialize_default_from_null")]
    pub crate_types: BTreeSet<CrateType>,
    /// Absolute path to root source file of target
    pub src_path: PathBuf,
    /// Edition, defaulting to package edition
    pub edition: Option<Edition>,
    /// Required features
    #[serde(deserialize_with = "deserialize_default_from_null")]
    #[serde(rename = "required-features")]
    #[serde(default)]
    pub required_features: BTreeSet<String>,
    /// Target has doctests that `cargo test` should extract and build/run
    pub doctest: bool,
}

impl ManifestTarget {
    pub fn kind(&self) -> TargetKind {
        *self.kind.iter().next().expect("need at least one kind")
    }

    pub fn kind_bench(&self) -> bool {
        self.kind.contains(&TargetKind::Bench)
    }

    pub fn kind_bin(&self) -> bool {
        self.kind.contains(&TargetKind::Bin)
    }

    pub fn kind_rlib(&self) -> bool {
        self.kind.contains(&TargetKind::Rlib)
    }

    pub fn kind_lib(&self) -> bool {
        self.kind_rlib() || self.kind.contains(&TargetKind::Lib)
    }

    pub fn kind_proc_macro(&self) -> bool {
        self.kind.contains(&TargetKind::ProcMacro)
    }

    pub fn kind_custom_build(&self) -> bool {
        self.kind.contains(&TargetKind::CustomBuild)
    }

    pub fn kind_test(&self) -> bool {
        self.kind.contains(&TargetKind::Test)
    }

    pub fn kind_example(&self) -> bool {
        self.kind.contains(&TargetKind::Example)
    }

    pub fn kind_staticlib(&self) -> bool {
        self.kind.contains(&TargetKind::Staticlib)
    }

    pub fn kind_cdylib(&self) -> bool {
        self.kind.contains(&TargetKind::Cdylib)
    }

    pub fn crate_rlib(&self) -> bool {
        self.crate_types.contains(&CrateType::Rlib)
    }

    pub fn crate_dylib(&self) -> bool {
        self.crate_types.contains(&CrateType::Dylib)
    }

    pub fn crate_staticlib(&self) -> bool {
        self.crate_types.contains(&CrateType::Staticlib)
    }

    pub fn crate_cdylib(&self) -> bool {
        self.crate_types.contains(&CrateType::Cdylib)
    }

    pub fn crate_lib(&self) -> bool {
        self.crate_rlib() || self.crate_dylib() || self.crate_types.contains(&CrateType::Lib)
    }

    pub fn crate_bin(&self) -> bool {
        self.crate_types.contains(&CrateType::Bin)
    }

    pub fn crate_proc_macro(&self) -> bool {
        self.crate_types.contains(&CrateType::ProcMacro)
    }
}

/// Resolved dependencies
#[derive(Debug, Deserialize)]
pub struct Resolve {
    /// Root package of the workspace
    #[serde(with = "As::<Option<PackageIdFromSpec>>")]
    pub root: Option<PackageId>,
    pub nodes: Vec<Node>,
}

/// Resolved dependencies for a particular package
#[derive(Debug, Deserialize)]
pub struct Node {
    /// Package
    #[serde(with = "As::<PackageIdFromSpec>")]
    pub id: PackageId,
    /// Dependencies with rename information
    pub deps: Vec<NodeDep>,
}

/// Resolved dependencies with rename information
#[derive(Debug, Deserialize)]
pub struct NodeDep {
    /// Package id for dependency
    #[serde(with = "As::<PackageIdFromSpec>")]
    pub pkg: PackageId,
    /// Local manifest's name for the dependency. Deprecated -- if using `-Z
    /// bindeps`, use the `extern_name` from `NodeDepKind` instead of this.
    #[serde(deserialize_with = "deserialize_empty_string_as_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub dep_kinds: Vec<NodeDepKind>,
}

fn deserialize_empty_string_as_none<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let string = String::deserialize(deserializer)?;

    // Cargo metadata contains "name":"" for artifact dependencies.
    if string.is_empty() {
        Ok(None)
    } else {
        Ok(Some(string))
    }
}

#[derive(Debug, Deserialize, Eq, PartialEq, Hash)]
pub struct NodeDepKind {
    #[serde(deserialize_with = "deserialize_default_from_null")]
    pub kind: DepKind,
    /// Platform config
    pub target: Option<PlatformExpr>,

    // vvvvv The fields below are introduced for `-Z bindeps`.
    /// Artifact's crate type, e.g. staticlib, cdylib, bin...
    pub artifact: Option<ArtifactKind>,
    /// What the manifest calls the crate.
    pub extern_name: Option<String>,
    /// Equivalent to `{ target = "..." }` in an artifact dependency requirement.
    pub compile_target: Option<String>,
    /// Executable name for an artifact binary dependency.
    pub bin_name: Option<String>,
    // ^^^^^ The fields above are introduced for `-Z bindeps`.
}

impl NodeDepKind {
    // The dep_kind assumed for `extra_deps` fixups.
    pub const ORDINARY: Self = NodeDepKind {
        kind: DepKind::Normal,
        target: None,
        artifact: None,
        extern_name: None,
        compile_target: None,
        bin_name: None,
    };

    pub fn target_req(&self) -> TargetReq<'_> {
        match self.artifact {
            None => TargetReq::Lib,
            Some(ArtifactKind::Bin(_) | ArtifactKind::EveryBin) => {
                if let Some(bin_name) = &self.bin_name {
                    TargetReq::Bin(bin_name)
                } else {
                    panic!("missing bin_name for artifact dependency {self:?}");
                }
            }
            Some(ArtifactKind::Staticlib) => TargetReq::Staticlib,
            Some(ArtifactKind::Cdylib) => TargetReq::Cdylib,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum TargetReq<'a> {
    Lib,
    Bin(&'a str),
    EveryBin,
    BuildScript,
    Staticlib,
    Cdylib,
    Sources,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[expect(dead_code)]
pub enum CompileMode {
    Build,
    RunCustomBuild,
    Test,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(rename_all = "kebab-case")]
pub enum CrateType {
    Bin,
    Dylib,
    Lib,
    ProcMacro,
    Rlib,
    Staticlib,
    Cdylib,
}

#[derive(
    Copy,
    Clone,
    Debug,
    Serialize,
    Deserialize,
    Eq,
    PartialEq,
    Ord,
    PartialOrd
)]
#[serde(rename_all = "kebab-case")]
pub enum TargetKind {
    Bench,
    Bin,
    CustomBuild,
    Example,
    Dylib,
    Lib,
    Rlib,
    ProcMacro,
    Test,
    Staticlib,
    Cdylib,
}

#[derive(Debug, Deserialize)]
#[expect(dead_code)]
pub enum BuildKind {
    Host,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, PartialOrd)]
pub enum Edition {
    #[serde(rename = "2015")]
    Rust2015,
    #[serde(rename = "2018")]
    Rust2018,
    #[serde(rename = "2021")]
    Rust2021,
    #[serde(rename = "2024")]
    Rust2024,
}

impl Display for Edition {
    fn fmt(&self, fmt: &mut fmt::Formatter) -> fmt::Result {
        let edition = match self {
            Edition::Rust2015 => "2015",
            Edition::Rust2018 => "2018",
            Edition::Rust2021 => "2021",
            Edition::Rust2024 => "2024",
        };
        fmt.write_str(edition)
    }
}

#[derive(Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Source {
    Local,
    CratesIo,
    Git { repo: String, commit_hash: String },
    Unrecognized(String),
}

impl<'de> Deserialize<'de> for Source {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let source: Option<String> = Deserialize::deserialize(deserializer)?;
        Ok(match source {
            None => Source::Local,
            Some(source) => parse_source(&source).unwrap_or(Source::Unrecognized(source)),
        })
    }
}

fn parse_source(source: &str) -> Option<Source> {
    if source == "registry+https://github.com/rust-lang/crates.io-index" {
        Some(Source::CratesIo)
    } else if let Some(rest) = source.strip_prefix("git+") {
        // Git sources take one of the following formats:
        //
        //   git+https://github.com/owner/repo.git?branch=patchv1#9f8e7d6c5b4a3210
        //   git+https://github.com/owner/repo.git?rev=9f8e7d6c5b4a3210#9f8e7d6c5b4a3210
        //   git+https://github.com/owner/repo.git?rev=9f8e7d6c5b4a3210
        //   git+https://github.com/owner/repo.git#9f8e7d6c5b4a3210
        //
        // At least one git commit hash is always present, but it may either be
        // in the "?rev=" or in the "#" or both.
        if let Some((address, commit_hash)) = rest.split_once('#') {
            if let Some((repo, _reference)) = address.split_once('?') {
                Some(Source::Git {
                    repo: repo.to_owned(),
                    commit_hash: commit_hash.to_owned(),
                })
            } else {
                Some(Source::Git {
                    repo: address.to_owned(),
                    commit_hash: commit_hash.to_owned(),
                })
            }
        } else if let Some((repo, commit_hash)) = rest.split_once("?rev=") {
            Some(Source::Git {
                repo: repo.to_owned(),
                commit_hash: commit_hash.to_owned(),
            })
        } else {
            None
        }
    } else {
        None
    }
}

struct PackageIdFromSpec;

impl<'de> Visitor<'de> for PackageIdFromSpec {
    type Value = PackageId;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("package id string")
    }

    fn visit_str<E>(self, string: &str) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        let spec =
            cargo::workspace::PackageIdSpec::parse(string).map_err(serde::de::Error::custom)?;

        let name = InternedString::new(spec.name());

        let Some(version) = spec.version() else {
            return Err(E::custom(format!("missing version for pkgid: {spec}")));
        };

        let mut url = url::Url::parse(string)
            .map_err(|e| E::custom(format!("bad package spec URL {string}: {e}")))?;
        url.set_fragment(None);
        let source_id = cargo::workspace::SourceId::from_url(url.as_str())
            .map_err(|e| E::custom(format!("bad source URL for pkgid {spec}: {e}")))?;

        Ok(PackageId::new(name, version, source_id))
    }
}

impl<'de> DeserializeAs<'de, PackageId> for PackageIdFromSpec {
    fn deserialize_as<D>(deserializer: D) -> Result<PackageId, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_str(PackageIdFromSpec)
    }
}

#[cfg(test)]
mod test {
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    use super::ArtifactKind;
    use super::CrateType;
    use super::DepKind;
    use super::ManifestTarget;
    use super::NodeDepKind;
    use super::Source;
    use super::TargetKind;
    use super::parse_source;

    #[test]
    fn test_parses_source_git() {
        for source in [
            "git+https://github.com/facebookincubator/reindeer?branch=patchv1#abcdef1234567890abcdef1234567890abcdef00",
            "git+https://github.com/facebookincubator/reindeer?rev=abcdef123#abcdef1234567890abcdef1234567890abcdef00",
            "git+https://github.com/facebookincubator/reindeer?rev=abcdef1234567890abcdef1234567890abcdef00",
            "git+https://github.com/facebookincubator/reindeer#abcdef1234567890abcdef1234567890abcdef00",
        ] {
            assert_eq!(
                parse_source(source),
                Some(Source::Git {
                    repo: "https://github.com/facebookincubator/reindeer".to_owned(),
                    commit_hash: "abcdef1234567890abcdef1234567890abcdef00".to_owned(),
                }),
            );
        }
    }

    // Invariant: parse_source recognizes the canonical crates.io registry URL
    #[test]
    fn test_parse_source_crates_io() {
        assert_eq!(
            parse_source("registry+https://github.com/rust-lang/crates.io-index"),
            Some(Source::CratesIo),
        );
    }

    // Invariant: parse_source returns None for unrecognized source formats
    #[test]
    fn test_parse_source_unrecognized() {
        assert_eq!(parse_source(""), None);
        assert_eq!(parse_source("path+file:///local/crate"), None);
        assert_eq!(
            parse_source("registry+https://example.com/custom-registry"),
            None,
        );
    }

    // Invariant: parse_source returns None for git URL with no commit hash anywhere
    #[test]
    fn test_parse_source_git_no_hash() {
        assert_eq!(parse_source("git+https://github.com/owner/repo.git"), None);
    }

    // Invariant: ArtifactKind deserializes "bin" as EveryBin, not Bin("bin")
    #[test]
    fn test_artifact_kind_deserialize_bin() {
        let kind: ArtifactKind = serde_json::from_str("\"bin\"").unwrap();
        assert_eq!(kind, ArtifactKind::EveryBin);
    }

    // Invariant: ArtifactKind deserializes "staticlib" and "cdylib" as named variants
    #[test]
    fn test_artifact_kind_deserialize_staticlib_cdylib() {
        let kind: ArtifactKind = serde_json::from_str("\"staticlib\"").unwrap();
        assert_eq!(kind, ArtifactKind::Staticlib);

        let kind: ArtifactKind = serde_json::from_str("\"cdylib\"").unwrap();
        assert_eq!(kind, ArtifactKind::Cdylib);
    }

    // Invariant: ArtifactKind deserializes "bin:<name>" as Bin(name)
    #[test]
    fn test_artifact_kind_deserialize_named_bin() {
        let kind: ArtifactKind = serde_json::from_str("\"bin:my-tool\"").unwrap();
        assert_eq!(kind, ArtifactKind::Bin("my-tool".to_owned()));
    }

    // Invariant: ArtifactKind deserialization rejects unknown strings
    #[test]
    fn test_artifact_kind_deserialize_invalid() {
        let result = serde_json::from_str::<ArtifactKind>("\"dylib\"");
        assert!(result.is_err());

        let result = serde_json::from_str::<ArtifactKind>("\"unknown\"");
        assert!(result.is_err());
    }

    // Invariant: deserialize_empty_string_as_none maps "" to None and non-empty to Some
    #[test]
    fn test_deserialize_empty_string_as_none() {
        #[derive(serde::Deserialize)]
        struct Wrapper {
            #[serde(deserialize_with = "super::deserialize_empty_string_as_none")]
            value: Option<String>,
        }

        let w: Wrapper = serde_json::from_str(r#"{"value": ""}"#).unwrap();
        assert_eq!(w.value, None);

        let w: Wrapper = serde_json::from_str(r#"{"value": "hello"}"#).unwrap();
        assert_eq!(w.value, Some("hello".to_owned()));
    }

    // Invariant: deserialize_default_from_null maps null to Default::default()
    #[test]
    fn test_deserialize_default_from_null() {
        #[derive(serde::Deserialize)]
        struct Wrapper {
            #[serde(deserialize_with = "super::deserialize_default_from_null")]
            items: Vec<String>,
        }

        let w: Wrapper = serde_json::from_str(r#"{"items": null}"#).unwrap();
        assert!(w.items.is_empty());

        let w: Wrapper = serde_json::from_str(r#"{"items": ["a", "b"]}"#).unwrap();
        assert_eq!(w.items, vec!["a", "b"]);
    }

    // Invariant: kind_lib returns true for both Rlib and Lib target kinds
    #[test]
    fn test_manifest_target_kind_lib() {
        let target = ManifestTarget {
            name: "foo".to_owned(),
            kind: BTreeSet::from([TargetKind::Rlib]),
            crate_types: BTreeSet::new(),
            src_path: PathBuf::from("src/lib.rs"),
            edition: None,
            required_features: BTreeSet::new(),
            doctest: false,
        };
        assert!(target.kind_lib());
        assert!(!target.kind_proc_macro());

        let target = ManifestTarget {
            name: "bar".to_owned(),
            kind: BTreeSet::from([TargetKind::Lib]),
            crate_types: BTreeSet::new(),
            src_path: PathBuf::from("src/lib.rs"),
            edition: None,
            required_features: BTreeSet::new(),
            doctest: false,
        };
        assert!(target.kind_lib());
    }

    // Invariant: kind_proc_macro only returns true for ProcMacro kind
    #[test]
    fn test_manifest_target_kind_proc_macro() {
        let target = ManifestTarget {
            name: "derive_foo".to_owned(),
            kind: BTreeSet::from([TargetKind::ProcMacro]),
            crate_types: BTreeSet::from([CrateType::ProcMacro]),
            src_path: PathBuf::from("src/lib.rs"),
            edition: None,
            required_features: BTreeSet::new(),
            doctest: false,
        };
        assert!(target.kind_proc_macro());
        assert!(!target.kind_lib());
    }

    // Invariant: crate_lib returns true for Rlib, Dylib, or Lib crate types
    #[test]
    fn test_manifest_target_crate_lib() {
        let target = ManifestTarget {
            name: "foo".to_owned(),
            kind: BTreeSet::from([TargetKind::Lib]),
            crate_types: BTreeSet::from([CrateType::Rlib]),
            src_path: PathBuf::from("src/lib.rs"),
            edition: None,
            required_features: BTreeSet::new(),
            doctest: false,
        };
        assert!(target.crate_lib());

        let target = ManifestTarget {
            name: "bar".to_owned(),
            kind: BTreeSet::from([TargetKind::Lib]),
            crate_types: BTreeSet::from([CrateType::Dylib]),
            src_path: PathBuf::from("src/lib.rs"),
            edition: None,
            required_features: BTreeSet::new(),
            doctest: false,
        };
        assert!(target.crate_lib());

        let bin_target = ManifestTarget {
            name: "baz".to_owned(),
            kind: BTreeSet::from([TargetKind::Bin]),
            crate_types: BTreeSet::from([CrateType::Bin]),
            src_path: PathBuf::from("src/main.rs"),
            edition: None,
            required_features: BTreeSet::new(),
            doctest: false,
        };
        assert!(!bin_target.crate_lib());
    }

    // Invariant: target_req returns Lib when artifact is None
    #[test]
    fn test_node_dep_kind_target_req_lib() {
        assert_eq!(NodeDepKind::ORDINARY.target_req(), super::TargetReq::Lib);
    }

    // Invariant: target_req returns Staticlib/Cdylib for those artifact kinds
    #[test]
    fn test_node_dep_kind_target_req_staticlib_cdylib() {
        let dep = NodeDepKind {
            kind: DepKind::Normal,
            target: None,
            artifact: Some(ArtifactKind::Staticlib),
            extern_name: None,
            compile_target: None,
            bin_name: None,
        };
        assert_eq!(dep.target_req(), super::TargetReq::Staticlib);

        let dep = NodeDepKind {
            kind: DepKind::Normal,
            target: None,
            artifact: Some(ArtifactKind::Cdylib),
            extern_name: None,
            compile_target: None,
            bin_name: None,
        };
        assert_eq!(dep.target_req(), super::TargetReq::Cdylib);
    }

    // Invariant: target_req returns Bin(name) when artifact is Bin/EveryBin with bin_name
    #[test]
    fn test_node_dep_kind_target_req_bin_with_name() {
        let dep = NodeDepKind {
            kind: DepKind::Normal,
            target: None,
            artifact: Some(ArtifactKind::EveryBin),
            extern_name: None,
            compile_target: None,
            bin_name: Some("my-bin".to_owned()),
        };
        assert_eq!(dep.target_req(), super::TargetReq::Bin("my-bin"));
    }

    // Invariant: target_req panics for Bin/EveryBin without bin_name
    #[test]
    #[should_panic(expected = "missing bin_name")]
    fn test_node_dep_kind_target_req_bin_panics_without_name() {
        let dep = NodeDepKind {
            kind: DepKind::Normal,
            target: None,
            artifact: Some(ArtifactKind::EveryBin),
            extern_name: None,
            compile_target: None,
            bin_name: None,
        };
        dep.target_req();
    }
}
