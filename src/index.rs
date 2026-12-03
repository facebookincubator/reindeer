/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Index for Cargo metadata, and various useful traversals.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::hash_map;
use std::panic;
use std::rc::Rc;
use std::thread;

use anyhow::Context as _;
use anyhow::bail;
use cargo::workspace::PackageId;
use foldhash::HashMap;
use foldhash::HashSet;
use semver::VersionReq;

use crate::buck::Name;
use crate::cargo::ArtifactKind;
use crate::cargo::DepKind;
use crate::cargo::Manifest;
use crate::cargo::ManifestDep;
use crate::cargo::ManifestTarget;
use crate::cargo::Metadata;
use crate::cargo::Node;
use crate::cargo::NodeDep;
use crate::cargo::NodeDepKind;
use crate::cargo::TargetKind;
use crate::cargo::TargetReq;
use crate::config::Config;
use crate::config::parse_cfg_kv;
use crate::fixups::Fixups;
use crate::fixups::FixupsCache;
use crate::platform::PlatformConfig;
use crate::platform::PlatformExpr;
use crate::platform::PlatformName;

/// Index for interesting things in Cargo metadata
pub struct Index<'meta> {
    config: &'meta Config,
    /// Map a PackageId to the Manifest (package) with its details
    pkgid_to_pkg: HashMap<PackageId, &'meta Manifest>,
    /// Map a PackageId to a Node (ie all the details of a resolve dependency)
    pkgid_to_node: HashMap<PackageId, &'meta Node>,
    /// Per-platform feature resolution.
    pkgid_platform_features: HashMap<(PackageId, &'meta PlatformName), ResolvedFeatures<'meta>>,
    /// Represents the Cargo.toml itself, if not a virtual manifest.
    pub root_pkg: Option<&'meta Manifest>,
    /// All packages considered part of the workspace.
    pub workspace_members: Vec<&'meta Manifest>,
    /// Faster lookup for workspace members
    workspace_packages: HashSet<PackageId>,
    /// Set of package IDs from which at least one target is public mapped to an optional rename
    pub public_packages: BTreeMap<PackageId, Option<&'meta str>>,
    /// Set of public targets. These consist of:
    /// - root_pkg, if it is being made public (aka "real", and not just a pseudo package)
    /// - first-order dependencies of root_pkg, including artifact dependencies
    public_targets: BTreeMap<(PackageId, TargetReq<'meta>), Option<&'meta str>>,
}

#[derive(Debug, Clone)]
pub struct ResolvedDep<'meta> {
    pub package: &'meta Manifest,
    pub rename: &'meta str,
    pub dep_kind: &'meta NodeDepKind,
}

#[derive(Debug, Default)]
pub struct ResolvedFeatures<'meta> {
    /// Is this crate present in the dependency graph.
    ///
    /// A disabled optional dependency might have nonempty `features` in the
    /// case of "dep?/feature" feature syntax.
    pub enabled: bool,
    /// If the crate is present or will become present, which of its features
    /// are to be enabled.
    pub features: BTreeSet<&'meta str>,
    /// If the crate is present or will become present, what dependencies it
    /// would have.
    pub deps: HashSet<(&'meta str, &'meta NodeDepKind, PackageId)>,
}

impl<'meta> Index<'meta> {
    /// Construct an index for a set of Cargo metadata to allow convenient and efficient
    /// queries. The metadata represents a top level package and all its transitive
    /// dependencies.
    pub fn new(
        config: &'meta Config,
        metadata: &'meta Metadata,
        fixups: &FixupsCache<'meta>,
    ) -> anyhow::Result<Index<'meta>> {
        let pkgid_to_pkg: HashMap<_, _> = metadata.packages.iter().map(|m| (m.id, m)).collect();

        let root_pkg = metadata.resolve.root.as_ref().map(|root_pkgid| {
            *pkgid_to_pkg
                .get(root_pkgid)
                .expect("couldn't identify unambiguous top-level crate")
        });

        let top_levels = if config.include_top_level {
            Some(
                root_pkg
                    .context("`include_top_level = true` is not supported on a virtual manifest")?
                    .id,
            )
        } else {
            None
        };

        let workspace_members: Vec<_> = metadata
            .workspace_members
            .iter()
            .filter_map(|pkgid| pkgid_to_pkg.get(pkgid).copied())
            .collect();

        let mut index = Index {
            config,
            pkgid_to_pkg,
            pkgid_to_node: metadata.resolve.nodes.iter().map(|n| (n.id, n)).collect(),
            pkgid_platform_features: HashMap::default(),
            root_pkg,
            workspace_packages: workspace_members.iter().map(|x| x.id).collect(),
            workspace_members,
            public_packages: BTreeMap::new(),
            public_targets: BTreeMap::new(),
        };

        // Keep an index of renamed crates, mapping from _ normalized name to actual name.
        // Only the root package's renames matter. We don't attempt to merge different
        // rename choices made by different workspace members.
        let dep_renamed: HashMap<String, &'meta str> = root_pkg
            .iter()
            .flat_map(|root_pkg| &root_pkg.dependencies)
            .filter_map(|dep| {
                let rename = dep.rename.as_deref()?;
                Some((rename.replace('-', "_"), rename))
            })
            .collect();

        let mut manifest_deps = HashMap::default();
        for (&pkgid, node) in &index.pkgid_to_node {
            for node_dep in &node.deps {
                let manifest = index.pkgid_to_pkg[&node_dep.pkg];
                for dep_kind in &node_dep.dep_kinds {
                    manifest_deps
                        .entry((
                            pkgid,
                            manifest.name.as_str(),
                            dep_kind.kind,
                            &dep_kind.target,
                        ))
                        .or_insert_with(Vec::new)
                        .push((node_dep, dep_kind, manifest));
                }
            }
        }

        // Resolution only ever adds to the resolved features, so resolving each
        // platform's workspace features independently and merging the results
        // produces the same result as resolving them all into one map. The
        // per-platform resolutions overlap where they reach a platform's
        // execution platforms.
        //
        // A package whose build script runs on any platform gets a build script
        // target that is compatible with every platform the package supports,
        // so its build-dependencies are needed on all of those platforms.
        // Whether the build script runs depends on which platforms the package
        // is enabled for, so iterate to a fixed point.
        let mut buildscript_pkgs = HashSet::default();
        loop {
            let per_platform = thread::scope(|scope| {
                let handles = config
                    .platform
                    .iter()
                    .map(|(platform_name, platform_config)| {
                        let index = &index;
                        let manifest_deps = &manifest_deps;
                        let buildscript_pkgs = &buildscript_pkgs;
                        scope.spawn(move || -> anyhow::Result<_> {
                            let mut pkgid_platform_features = HashMap::default();
                            let mut resolve = FeatureResolver {
                                pkgid_platform_features: &mut pkgid_platform_features,
                                pkgid_to_pkg: &index.pkgid_to_pkg,
                                manifest_deps,
                                config,
                                buildscript_pkgs,
                                fixups: ResolverFixups {
                                    cache: fixups,
                                    by_pkg: HashMap::default(),
                                },
                            };
                            // Feature selection for the current workspace.
                            for pkg in &index.workspace_members {
                                resolve.enable_crate_for_platform(pkg.id, platform_name)?;
                                if let Some(features) = &platform_config.features {
                                    for feature in features {
                                        resolve.enable_feature_for_platform(
                                            pkg.id,
                                            platform_name,
                                            feature,
                                        )?;
                                    }
                                } else if pkg.features.contains_key("default") {
                                    resolve.enable_feature_for_platform(
                                        pkg.id,
                                        platform_name,
                                        "default",
                                    )?;
                                }
                            }
                            Ok(pkgid_platform_features)
                        })
                    })
                    .collect::<Vec<_>>();
                handles
                    .into_iter()
                    .map(|handle| {
                        handle
                            .join()
                            .unwrap_or_else(|err| panic::resume_unwind(err))
                    })
                    .collect::<Vec<_>>()
            });
            let mut pkgid_platform_features = HashMap::default();
            for platform_features in per_platform {
                for (key, resolved) in platform_features? {
                    match pkgid_platform_features.entry(key) {
                        hash_map::Entry::Vacant(entry) => {
                            entry.insert(resolved);
                        }
                        hash_map::Entry::Occupied(mut entry) => {
                            let entry = entry.get_mut();
                            entry.enabled |= resolved.enabled;
                            entry.features.extend(resolved.features);
                            entry.deps.extend(resolved.deps);
                        }
                    }
                }
            }

            let mut changed = false;
            for (&(pkgid, platform_name), resolved) in &pkgid_platform_features {
                if resolved.enabled
                    && !buildscript_pkgs.contains(&pkgid)
                    && fixups
                        .get(index.pkgid_to_pkg[&pkgid])?
                        .has_buildscript_for_platform(platform_name)
                {
                    buildscript_pkgs.insert(pkgid);
                    changed = true;
                }
            }

            index.pkgid_platform_features = pkgid_platform_features;
            if !changed {
                break;
            }
        }

        // Compute public set, with pkgid mapped to rename if it has one. Public set is
        // anything in top_levels, or first-order dependencies of any workspace member.
        let mut public_targets = BTreeMap::new();
        for platform_name in config.platform.keys() {
            for member in &index.workspace_members {
                for target in &member.targets {
                    for dep in index.resolved_deps_for_target(member, target, platform_name) {
                        let rename = dep_renamed.get(dep.rename).copied();
                        public_targets.insert((dep.package.id, dep.dep_kind.target_req()), rename);
                    }
                }
            }
        }
        if let Some(top_level) = top_levels {
            public_targets.insert((top_level, TargetReq::Lib), None);
            public_targets.insert((top_level, TargetReq::EveryBin), None);
        }
        index.public_targets = public_targets;

        for (&(id, _), &rename) in &index.public_targets {
            index.public_packages.insert(id, rename);
        }

        Ok(index)
    }

    /// Test if a package is the root package
    pub fn is_root_package(&self, pkg: &Manifest) -> bool {
        match self.root_pkg {
            Some(root_pkg) => root_pkg.id == pkg.id,
            None => false,
        }
    }

    /// Test if there is any target from the package which is public
    pub fn is_public_package(&self, pkg: &Manifest) -> bool {
        self.public_packages.contains_key(&pkg.id)
    }

    /// Test if this is a workspace member
    pub fn is_workspace_package(&self, pkg: &Manifest) -> bool {
        self.workspace_packages.contains(&pkg.id)
    }

    /// Test if a specific target from a package is public
    pub fn is_public_target(&self, pkg: &Manifest, target_req: TargetReq) -> bool {
        self.public_targets.contains_key(&(pkg.id, target_req))
    }

    /// Return the package public rule name.
    pub fn public_rule_name(&self, pkg: &'meta Manifest) -> Name {
        Name(match self.public_packages.get(&pkg.id) {
            Some(None) | None => pkg.name.to_owned(), // Package name
            Some(&Some(rename)) => rename.to_owned(), // Rename
        })
    }

    pub fn compatible_platforms(&self, pkg: &Manifest) -> BTreeSet<&'meta PlatformName> {
        let mut compatible_platforms = BTreeSet::new();
        for platform_name in self.config.platform.keys() {
            if let Some(resolve) = self.pkgid_platform_features.get(&(pkg.id, platform_name))
                && resolve.enabled
            {
                compatible_platforms.insert(platform_name);
            }
        }
        compatible_platforms
    }

    /// Return the set of features resolved for a particular package
    pub fn resolved_features(
        &self,
        pkg: &Manifest,
        platform_name: &PlatformName,
    ) -> BTreeSet<&str> {
        let mut features = BTreeSet::new();
        if let Some(resolve) = self.pkgid_platform_features.get(&(pkg.id, platform_name)) {
            for &feature in &resolve.features {
                if !feature.starts_with("dep:") {
                    features.insert(feature);
                }
            }
        }
        features
    }

    /// Return resolved dependencies for a target.
    pub fn resolved_deps_for_target(
        &self,
        pkg: &'meta Manifest,
        tgt: &'meta ManifestTarget,
        platform_name: &PlatformName,
    ) -> impl Iterator<Item = ResolvedDep<'meta>> + '_ {
        // Target must be the target for the given package.
        assert!(pkg.targets.contains(tgt));

        let mut resolved_deps = HashMap::default();

        if let Some(resolve) = self.pkgid_platform_features.get(&(pkg.id, platform_name)) {
            for &(rename, dep_kind, dep_id) in &resolve.deps {
                if match dep_kind.kind {
                    DepKind::Normal => {
                        tgt.kind_lib()
                            || tgt.kind_proc_macro()
                            || tgt.kind_bin()
                            || tgt.kind_cdylib()
                            || tgt.kind_staticlib()
                    }
                    DepKind::Dev => tgt.kind_bench() || tgt.kind_test() || tgt.kind_example(),
                    DepKind::Build => tgt.kind_custom_build(),
                } {
                    let dep = &self.pkgid_to_pkg[&dep_id];
                    // Key by everything except `target`.
                    let NodeDepKind {
                        kind,
                        target: _,
                        artifact,
                        extern_name,
                        compile_target,
                        bin_name,
                    } = dep_kind;
                    let (unconditional_deps, conditional_deps) = resolved_deps
                        .entry((
                            &dep.id,
                            kind,
                            artifact,
                            extern_name,
                            compile_target,
                            bin_name,
                        ))
                        .or_insert_with(|| (vec![], vec![]));
                    let v = (rename, dep_kind, dep);
                    if dep_kind.target.is_none() {
                        unconditional_deps.push(v);
                    } else {
                        conditional_deps.push(v);
                    };
                }
            }
        }

        resolved_deps
            .into_iter()
            .flat_map(|((pkgid, ..), (unconditional_deps, conditional_deps))| {
                // When there are "unconditional" deps (i.e. `target` is None),
                // all "conditional" deps are ignored. AFAIK, it's not possible
                // to have more than one "unconditional" dep. Make sure that
                // assumption holds up because otherwise it means somewhere
                // in `resolved_deps` we did something wrong.
                match unconditional_deps.len() {
                    0 => conditional_deps,
                    1 => unconditional_deps,
                    _ => panic!(
                        "`{}` had more than one unconditional dep for `{}` {:?}",
                        pkg.name, pkgid, unconditional_deps,
                    ),
                }
            })
            .map(|(rename, dep_kind, dep)| ResolvedDep {
                package: dep,
                rename,
                dep_kind,
            })
    }
}

/// Information referenced while computing feature resolution for an Index.
struct FeatureResolver<'a, 'meta> {
    pkgid_platform_features:
        &'a mut HashMap<(PackageId, &'meta PlatformName), ResolvedFeatures<'meta>>,
    pkgid_to_pkg: &'a HashMap<PackageId, &'meta Manifest>,
    manifest_deps: &'a HashMap<
        (PackageId, &'meta str, DepKind, &'meta Option<PlatformExpr>),
        Vec<(&'meta NodeDep, &'meta NodeDepKind, &'meta Manifest)>,
    >,
    config: &'meta Config,
    /// Packages whose build script runs on at least one platform.
    buildscript_pkgs: &'a HashSet<PackageId>,
    fixups: ResolverFixups<'a, 'meta>,
}

/// Memoizes `FixupsCache::get` for one `FeatureResolver`, so that resolvers
/// running in parallel do not contend on `FixupsCache`'s lock.
struct ResolverFixups<'a, 'meta> {
    cache: &'a FixupsCache<'meta>,
    by_pkg: HashMap<PackageId, Rc<Fixups<'meta>>>,
}

impl<'meta> ResolverFixups<'_, 'meta> {
    fn get(&mut self, pkg: &'meta Manifest) -> anyhow::Result<Rc<Fixups<'meta>>> {
        if let Some(fixups) = self.by_pkg.get(&pkg.id) {
            return Ok(Rc::clone(fixups));
        }
        let fixups = Rc::new(self.cache.get(pkg)?);
        self.by_pkg.insert(pkg.id, Rc::clone(&fixups));
        Ok(fixups)
    }
}

impl<'a, 'meta> FeatureResolver<'a, 'meta> {
    fn enable_crate_for_platform(
        &mut self,
        pkgid: PackageId,
        platform_name: &'meta PlatformName,
    ) -> anyhow::Result<()> {
        let resolve = self
            .pkgid_platform_features
            .entry((pkgid, platform_name))
            .or_insert_with(ResolvedFeatures::default);
        if resolve.enabled {
            // Already been enabled.
            return Ok(());
        }

        resolve.enabled = true;

        // Omit dependencies according to fixups.
        let pkg = self.pkgid_to_pkg[&pkgid];
        let fixups = self.fixups.get(pkg)?;

        // Go through the manifest dependencies and enable all that are non-optional.
        for manifest_dep in &pkg.dependencies {
            if !manifest_dep.optional
                && self.is_dep_kind_enabled(pkgid, manifest_dep.kind, platform_name, &fixups)
                && self.evaluate_target_cfg(&manifest_dep.target, platform_name, &fixups)
                && !fixups.omit_dep(
                    platform_name,
                    manifest_dep.rename.as_ref().unwrap_or(&manifest_dep.name),
                    manifest_dep.kind,
                )
            {
                let node_dep = self.resolve_dep(pkgid, manifest_dep)?;
                for dep_kind in &node_dep.dep_kinds {
                    self.pkgid_platform_features
                        .entry((pkgid, platform_name))
                        .or_insert_with(ResolvedFeatures::default)
                        .deps
                        .insert((
                            node_dep
                                .name
                                .as_deref()
                                .or(dep_kind.extern_name.as_deref())
                                .unwrap(),
                            dep_kind,
                            node_dep.pkg,
                        ));
                }
                for dep_platform_name in platforms_for_dependency(
                    node_dep,
                    manifest_dep,
                    self.pkgid_to_pkg[&node_dep.pkg],
                    platform_name,
                    &self.config.platform[platform_name],
                ) {
                    self.enable_crate_for_platform(node_dep.pkg, dep_platform_name)?;
                    if manifest_dep.uses_default_features
                        && self.pkgid_to_pkg[&node_dep.pkg]
                            .features
                            .contains_key("default")
                    {
                        self.enable_feature_for_platform(
                            node_dep.pkg,
                            dep_platform_name,
                            "default",
                        )?;
                    }
                    for required_feature in &manifest_dep.features {
                        self.enable_feature_for_platform(
                            node_dep.pkg,
                            dep_platform_name,
                            required_feature,
                        )?;
                    }
                }
            }
        }
        Ok(())
    }

    fn enable_feature_for_platform(
        &mut self,
        pkgid: PackageId,
        platform_name: &'meta PlatformName,
        enable_feature: &'meta str,
    ) -> anyhow::Result<()> {
        let resolve = self
            .pkgid_platform_features
            .entry((pkgid, platform_name))
            .or_insert_with(ResolvedFeatures::default);
        if resolve.features.contains(enable_feature) {
            // Already been enabled.
            return Ok(());
        }

        // Omit features according to fixups.
        let pkg = self.pkgid_to_pkg[&pkgid];
        let fixups = self.fixups.get(pkg)?;
        if fixups.omit_feature(platform_name, enable_feature) {
            return Ok(());
        }

        if resolve.features.insert(enable_feature) {
            if let Some(enable_dependency) = enable_feature.strip_prefix("dep:") {
                self.enable_dependency_for_platform(pkgid, platform_name, enable_dependency)?;
            } else if let Some(required_features) = pkg.features.get(enable_feature) {
                for required_feature in required_features {
                    if let Some((dep, enable_feature)) = required_feature.split_once("/") {
                        let enable_dep = !dep.ends_with('?');
                        let dep = dep.strip_suffix('?').unwrap_or(dep);
                        // Find which dependency this feature refers to.
                        for manifest_dep in &self.pkgid_to_pkg[&pkgid].dependencies {
                            if dep == manifest_dep.rename.as_ref().unwrap_or(&manifest_dep.name)
                                && self.is_dep_kind_enabled(
                                    pkgid,
                                    manifest_dep.kind,
                                    platform_name,
                                    &fixups,
                                )
                                && self.evaluate_target_cfg(
                                    &manifest_dep.target,
                                    platform_name,
                                    &fixups,
                                )
                            {
                                let node_dep = self.resolve_dep(pkgid, manifest_dep)?;
                                let dep_platforms = platforms_for_dependency(
                                    node_dep,
                                    manifest_dep,
                                    self.pkgid_to_pkg[&node_dep.pkg],
                                    platform_name,
                                    &self.config.platform[platform_name],
                                );
                                if manifest_dep.optional && enable_dep {
                                    if pkg.features.contains_key(dep) {
                                        self.enable_feature_for_platform(
                                            pkgid,
                                            platform_name,
                                            dep,
                                        )?;
                                    }
                                    self.enable_dependency_for_platform(pkgid, platform_name, dep)?;
                                    for &dep_platform_name in &dep_platforms {
                                        if manifest_dep.uses_default_features
                                            && self.pkgid_to_pkg[&node_dep.pkg]
                                                .features
                                                .contains_key("default")
                                        {
                                            self.enable_feature_for_platform(
                                                node_dep.pkg,
                                                dep_platform_name,
                                                "default",
                                            )?;
                                        }
                                        for required_feature in &manifest_dep.features {
                                            self.enable_feature_for_platform(
                                                node_dep.pkg,
                                                dep_platform_name,
                                                required_feature,
                                            )?;
                                        }
                                    }
                                }
                                for dep_platform_name in dep_platforms {
                                    self.enable_feature_for_platform(
                                        node_dep.pkg,
                                        dep_platform_name,
                                        enable_feature,
                                    )?;
                                }
                            }
                        }
                    } else {
                        self.enable_feature_for_platform(pkgid, platform_name, required_feature)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn enable_dependency_for_platform(
        &mut self,
        pkgid: PackageId,
        platform_name: &'meta PlatformName,
        enable_dependency: &'meta str,
    ) -> anyhow::Result<()> {
        // Omit dependencies according to fixups.
        let pkg = self.pkgid_to_pkg[&pkgid];
        let fixups = self.fixups.get(pkg)?;

        // Find the matching crate and enable it.
        for manifest_dep in &pkg.dependencies {
            if enable_dependency == manifest_dep.rename.as_ref().unwrap_or(&manifest_dep.name)
                && manifest_dep.optional
                && self.is_dep_kind_enabled(pkgid, manifest_dep.kind, platform_name, &fixups)
                && self.evaluate_target_cfg(&manifest_dep.target, platform_name, &fixups)
                && !fixups.omit_dep(platform_name, enable_dependency, manifest_dep.kind)
            {
                let node_dep = self.resolve_dep(pkgid, manifest_dep)?;
                for dep_kind in &node_dep.dep_kinds {
                    self.pkgid_platform_features
                        .entry((pkgid, platform_name))
                        .or_insert_with(ResolvedFeatures::default)
                        .deps
                        .insert((
                            node_dep
                                .name
                                .as_deref()
                                .or(dep_kind.extern_name.as_deref())
                                .unwrap(),
                            dep_kind,
                            node_dep.pkg,
                        ));
                }
                for dep_platform_name in platforms_for_dependency(
                    node_dep,
                    manifest_dep,
                    self.pkgid_to_pkg[&node_dep.pkg],
                    platform_name,
                    &self.config.platform[platform_name],
                ) {
                    self.enable_crate_for_platform(node_dep.pkg, dep_platform_name)?;
                    if manifest_dep.uses_default_features
                        && self.pkgid_to_pkg[&node_dep.pkg]
                            .features
                            .contains_key("default")
                    {
                        self.enable_feature_for_platform(
                            node_dep.pkg,
                            dep_platform_name,
                            "default",
                        )?;
                    }
                    for required_feature in &manifest_dep.features {
                        self.enable_feature_for_platform(
                            node_dep.pkg,
                            dep_platform_name,
                            required_feature,
                        )?;
                    }
                }
            }
        }
        Ok(())
    }

    /// There is a many-to-one relationship between ManifestDep and NodeDep. One
    /// ManifestDep is always fulfilled by a single NodeDep. But one NodeDep
    /// might fulfill many ManifestDep. For example in this case:
    ///
    /// ```toml
    /// [dependencies]
    /// example = "1"
    ///
    /// [target.'cfg(...)'.dependencies]
    /// example = { version = "1", features = ["feat"] }
    /// ```
    ///
    /// This package would have 2 ManifestDep dependencies on `example` in the
    /// unresolved dependency graph, both satisfied by the same 1 NodeDep on
    /// `example` in the resolved graph.
    ///
    /// The logic in this method is for finding which NodeDep fulfills a
    /// particular ManifestDep. A ManifestDep can involve multiple crates (for
    /// example a package's library and multiple of its binaries). We pick any
    /// one of those and find which NodeDep provides that crate. The same
    /// NodeDep will provide all the other crates in this ManifestDep too.
    fn resolve_dep(
        &self,
        pkgid: PackageId,
        manifest_dep: &'meta ManifestDep,
    ) -> anyhow::Result<&'meta NodeDep> {
        let Some(candidates) = self.manifest_deps.get(&(
            pkgid,
            manifest_dep.name.as_str(),
            manifest_dep.kind,
            &manifest_dep.target,
        )) else {
            bail!(
                "No candidates found for dependency {} of {pkgid}",
                manifest_dep.name,
            );
        };

        let mut matching_node_dep = None;
        let mut ambiguous = false;
        let mut produce_match = |node_dep: &'meta NodeDep| {
            ambiguous |= matching_node_dep.is_some_and(|prev: &NodeDep| prev.pkg != node_dep.pkg);
            matching_node_dep = Some(node_dep);
        };

        for (node_dep, dep_kind, manifest) in candidates {
            // Compare version.
            if manifest_dep.req != VersionReq::STAR && !manifest_dep.req.matches(&manifest.version)
            {
                continue;
            }

            // Locate the package's library target, if any.
            let mut library_target = None;
            for manifest_target in &manifest.targets {
                if manifest_target
                    .kind
                    .iter()
                    .any(|target_kind| match target_kind {
                        // Library targets.
                        TargetKind::Dylib
                        | TargetKind::Lib
                        | TargetKind::Rlib
                        | TargetKind::ProcMacro
                        | TargetKind::Staticlib
                        | TargetKind::Cdylib => true,
                        // Not library targets.
                        TargetKind::Bench
                        | TargetKind::Bin
                        | TargetKind::CustomBuild
                        | TargetKind::Example
                        | TargetKind::Test => false,
                    })
                {
                    if library_target.is_some() {
                        // Unexpected: multiple library targets in the same crate.
                        bail!(
                            "Unexpected: multiple library targets found in {}",
                            manifest.id,
                        );
                    }
                    library_target = Some(manifest_target);
                }
            }

            if let Some(node_artifact_kind) = &dep_kind.artifact {
                // Look for an artifact dependency.
                let Some(manifest_artifact) = &manifest_dep.artifact else {
                    continue;
                };

                if !manifest_artifact
                    .kinds
                    .iter()
                    .any(|manifest_artifact_kind| {
                        if let ArtifactKind::Bin(_) = manifest_artifact_kind {
                            *node_artifact_kind == ArtifactKind::EveryBin
                        } else {
                            *node_artifact_kind == *manifest_artifact_kind
                        }
                    })
                {
                    continue;
                }

                // Compare artifact name.
                if let Some(rename) = &manifest_dep.rename {
                    // If the ManifestDep has a rename, the NodeDepKind's
                    // extern_name will be that rename with a replacement of
                    // '-' -> '_'.
                    let expected_extern_name = rename.replace('-', "_");
                    if dep_kind.extern_name == Some(expected_extern_name) {
                        produce_match(node_dep);
                    }
                } else {
                    match node_artifact_kind {
                        // For bin artifacts without a rename, the extern_name
                        // will be based on bin_name.
                        ArtifactKind::Bin(_) | ArtifactKind::EveryBin => {
                            let Some(bin_name) = &dep_kind.bin_name else {
                                continue;
                            };
                            let expected_extern_name = bin_name.replace('-', "_");
                            if dep_kind.extern_name == Some(expected_extern_name) {
                                produce_match(node_dep);
                            }
                        }
                        // For staticlib and cdylib artifacts, the extern_name
                        // will be the package's library target's name.
                        ArtifactKind::Staticlib | ArtifactKind::Cdylib => {
                            if let Some(library_target) = library_target {
                                if dep_kind.extern_name.as_ref() == Some(&library_target.name) {
                                    produce_match(node_dep);
                                }
                            }
                        }
                    }
                }
            } else if manifest_dep
                .artifact
                .as_ref()
                .is_none_or(|artifact| artifact.lib)
            {
                // Look for library dependency.
                if let Some(rename) = &manifest_dep.rename {
                    let expected_node_name = rename.replace('-', "_");
                    if node_dep.name == Some(expected_node_name) {
                        produce_match(node_dep);
                    }
                } else if let Some(library_target) = library_target {
                    if node_dep.name.as_ref() == Some(&library_target.name) {
                        produce_match(node_dep);
                    }
                }
            }
        }

        if ambiguous {
            bail!(
                "Multiple matches found for dependency {} of {pkgid}",
                manifest_dep.name,
            );
        }

        let Some(unique_match) = matching_node_dep else {
            bail!(
                "No match found for dependency {} of {pkgid}",
                manifest_dep.name,
            );
        };

        Ok(unique_match)
    }

    /// Build-dependencies are only needed if fixups enable running the build
    /// script. Otherwise no Buck target is generated for the build script. If
    /// the build script runs on any platform, the build script target is
    /// generated for all platforms supported by the package.
    fn is_dep_kind_enabled(
        &self,
        pkgid: PackageId,
        kind: DepKind,
        platform_name: &PlatformName,
        fixups: &Fixups,
    ) -> bool {
        match kind {
            DepKind::Normal => true,
            DepKind::Build => {
                self.buildscript_pkgs.contains(&pkgid)
                    || fixups.has_buildscript_for_platform(platform_name)
            }
            DepKind::Dev => false,
        }
    }

    fn evaluate_target_cfg(
        &self,
        target: &Option<PlatformExpr>,
        platform_name: &'meta PlatformName,
        fixup: &Fixups,
    ) -> bool {
        let Some(platform_expr) = target else {
            return true;
        };

        let mut extra_cfgs = HashMap::default();
        for cfg in fixup.compute_rustc_cfg(platform_name) {
            parse_cfg_kv(&mut extra_cfgs, &cfg);
        }

        platform_expr.eval(&self.config.platform[platform_name], None, &extra_cfgs)
    }
}

fn platforms_for_dependency<'meta>(
    node_dep: &'meta NodeDep,
    manifest_dep: &'meta ManifestDep,
    manifest: &'meta Manifest,
    platform_name: &'meta PlatformName,
    platform_config: &'meta PlatformConfig,
) -> BTreeSet<&'meta PlatformName> {
    let mut is_target_dep = false;
    let mut is_exec_dep = false;

    // Cargo can merge normal and build edges; features belong to the current declaration.
    for dep_kind in node_dep.dep_kinds.iter().filter(|dep_kind| {
        dep_kind.kind == manifest_dep.kind && dep_kind.target == manifest_dep.target
    }) {
        match dep_kind.kind {
            DepKind::Normal => {
                if dep_kind.artifact.is_none()
                    && manifest.targets.iter().any(ManifestTarget::kind_proc_macro)
                {
                    is_exec_dep = true;
                } else {
                    is_target_dep = true;
                }
            }
            DepKind::Dev => {}
            DepKind::Build => {
                is_exec_dep = true;
            }
        }
    }

    let mut dep_platforms = BTreeSet::new();
    if is_target_dep {
        dep_platforms.insert(platform_name);
    }
    if is_exec_dep {
        dep_platforms.extend(&platform_config.execution_platforms);
    }
    dep_platforms
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use serde_json::json;

    use super::*;
    use crate::Paths;
    use crate::buck::BuckPath;
    use crate::gitignore::Gitignore;

    #[test]
    fn normal_and_build_dependency_features_are_separate() {
        assert_features_are_separated(false);
    }

    #[test]
    fn optional_build_dependency_features_are_separate() {
        assert_features_are_separated(true);
    }

    fn assert_features_are_separated(optional_build_dependency: bool) {
        // app uses shared as both a normal dependency and a build dependency.
        // Cargo merges them into one edge, but they compile for different platforms:
        // normal features belong on the target; build features belong on the host.
        // Making the build dependency optional must not change that separation.
        let host: PlatformName = serde_json::from_value(json!("host")).unwrap();
        let target: PlatformName = serde_json::from_value(json!("target")).unwrap();
        let platform = PlatformConfig {
            target: None,
            is_execution_platform: Some(false),
            features: None,
            execution_platforms: BTreeSet::from([host.clone()]),
            cfg: HashMap::default(),
        };
        let mut host_platform = platform.clone();
        host_platform.is_execution_platform = Some(true);
        let mut config = Config::default_for_test();
        config.platform = [(host.clone(), host_platform), (target.clone(), platform)]
            .into_iter()
            .collect();
        let package = |name: &str| {
            json!({
                "name": name,
                "version": "1.0.0",
                "id": format!("path+file:///{name}#{name}@1.0.0"),
                "source": null,
                "dependencies": [],
                "targets": [{
                    "name": name,
                    "kind": ["lib"],
                    "crate_types": ["lib"],
                    "src_path": "src/lib.rs",
                    "doctest": false,
                }],
                "features": {},
                "manifest_path": format!("{name}/Cargo.toml"),
                "authors": [],
                "edition": "2021",
            })
        };

        let mut app = package("app");
        // Build dependencies are only enabled when fixups run the build script.
        app["targets"].as_array_mut().unwrap().push(json!({
            "name": "build-script-build",
            "kind": ["custom-build"],
            "crate_types": ["bin"],
            "src_path": "build.rs",
            "doctest": false,
        }));
        app["dependencies"] = json!([
            {
                "name": "shared", "req": "1", "kind": null,
                "optional": false, "uses_default_features": false,
                "features": ["normal-feature"],
            },
            {
                "name": "shared", "req": "1", "kind": "build",
                "optional": optional_build_dependency, "uses_default_features": false,
                "features": ["build-feature"],
            },
        ]);
        if optional_build_dependency {
            app["features"] = json!({"default": ["dep:shared"]});
        }
        let mut shared = package("shared");
        shared["features"] = json!({"normal-feature": [], "build-feature": []});
        let metadata: Metadata = serde_json::from_value(json!({
            "packages": [app, shared],
            "workspace_members": ["path+file:///app#app@1.0.0"],
            "resolve": {
                "root": null,
                "nodes": [
                    {
                        "id": "path+file:///app#app@1.0.0",
                        "deps": [{
                            "name": "shared",
                            "pkg": "path+file:///shared#shared@1.0.0",
                            "dep_kinds": [
                                {"kind": null, "target": null},
                                {"kind": "build", "target": null},
                            ],
                        }],
                    },
                    {"id": "path+file:///shared#shared@1.0.0", "deps": []},
                ],
            },
        }))
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let paths = Paths {
            buck_package: BuckPath(PathBuf::new()),
            third_party_dir: directory.path().to_owned(),
            manifest_path: directory.path().join("Cargo.toml"),
            lockfile_path: directory.path().join("Cargo.lock"),
            cargo_home: directory.path().join(".cargo"),
        };
        let app_fixups = config
            .resolved_fixups_dir(&paths.third_party_dir)
            .join("app");
        fs::create_dir_all(&app_fixups).unwrap();
        fs::write(app_fixups.join("fixups.toml"), "buildscript.run = true\n").unwrap();
        let gitignore = Gitignore::empty();
        let fixups = FixupsCache::new(&config, &paths, &gitignore);
        let index = Index::new(&config, &metadata, &fixups).unwrap();
        let shared = &metadata.packages[1];
        assert_eq!(
            index.resolved_features(shared, &target),
            BTreeSet::from(["normal-feature"]),
        );
        assert!(
            index
                .resolved_features(shared, &host)
                .contains("build-feature")
        );
    }

    #[test]
    fn build_dependencies_where_build_script_does_not_run() {
        // The build script target is generated for every platform the package
        // supports, so it needs its build-dependencies on linux too.
        let sys_fixups = "buildscript.run = false\n\
                          ['cfg(target_os = \"macos\")']\n\
                          buildscript.run = true\n";
        assert!(sys_build_script_depends_on_gen(sys_fixups, "linux"));
        assert!(sys_build_script_depends_on_gen(sys_fixups, "macos"));
    }

    #[test]
    fn no_build_dependencies_if_build_script_never_runs() {
        let sys_fixups = "buildscript.run = false\n";
        assert!(!sys_build_script_depends_on_gen(sys_fixups, "linux"));
        assert!(!sys_build_script_depends_on_gen(sys_fixups, "macos"));
    }

    fn sys_build_script_depends_on_gen(sys_fixups: &str, platform: &str) -> bool {
        let host: PlatformName = serde_json::from_value(json!("host")).unwrap();
        let platform_config = |target_os: &str, is_execution_platform: bool| PlatformConfig {
            target: None,
            is_execution_platform: Some(is_execution_platform),
            features: None,
            execution_platforms: BTreeSet::from([host.clone()]),
            cfg: HashMap::from_iter([(
                "target_os".to_owned(),
                HashSet::from_iter([target_os.to_owned()]),
            )]),
        };
        let mut config = Config::default_for_test();
        config.platform = [
            ("host", platform_config("linux", true)),
            ("linux", platform_config("linux", false)),
            ("macos", platform_config("macos", false)),
        ]
        .into_iter()
        .map(|(name, platform_config)| {
            (
                serde_json::from_value(json!(name)).unwrap(),
                platform_config,
            )
        })
        .collect();

        let package = |name: &str| {
            json!({
                "name": name,
                "version": "1.0.0",
                "id": format!("path+file:///{name}#{name}@1.0.0"),
                "source": null,
                "dependencies": [],
                "targets": [{
                    "name": name,
                    "kind": ["lib"],
                    "crate_types": ["lib"],
                    "src_path": "src/lib.rs",
                    "doctest": false,
                }],
                "features": {},
                "manifest_path": format!("{name}/Cargo.toml"),
                "authors": [],
                "edition": "2021",
            })
        };
        let mut app = package("app");
        app["dependencies"] = json!([{
            "name": "sys", "req": "1", "kind": null,
            "optional": false, "uses_default_features": true, "features": [],
        }]);
        let mut sys = package("sys");
        sys["targets"].as_array_mut().unwrap().push(json!({
            "name": "build-script-build",
            "kind": ["custom-build"],
            "crate_types": ["bin"],
            "src_path": "build.rs",
            "doctest": false,
        }));
        sys["dependencies"] = json!([{
            "name": "gen", "req": "1", "kind": "build",
            "optional": false, "uses_default_features": true, "features": [],
        }]);
        let metadata: Metadata = serde_json::from_value(json!({
            "packages": [app, sys, package("gen")],
            "workspace_members": ["path+file:///app#app@1.0.0"],
            "resolve": {
                "root": null,
                "nodes": [
                    {
                        "id": "path+file:///app#app@1.0.0",
                        "deps": [{
                            "name": "sys",
                            "pkg": "path+file:///sys#sys@1.0.0",
                            "dep_kinds": [{"kind": null, "target": null}],
                        }],
                    },
                    {
                        "id": "path+file:///sys#sys@1.0.0",
                        "deps": [{
                            "name": "gen",
                            "pkg": "path+file:///gen#gen@1.0.0",
                            "dep_kinds": [{"kind": "build", "target": null}],
                        }],
                    },
                    {"id": "path+file:///gen#gen@1.0.0", "deps": []},
                ],
            },
        }))
        .unwrap();

        let directory = tempfile::tempdir().unwrap();
        let paths = Paths {
            buck_package: BuckPath(PathBuf::new()),
            third_party_dir: directory.path().to_owned(),
            manifest_path: directory.path().join("Cargo.toml"),
            lockfile_path: directory.path().join("Cargo.lock"),
            cargo_home: directory.path().join(".cargo"),
        };
        let sys_fixups_dir = config
            .resolved_fixups_dir(&paths.third_party_dir)
            .join("sys");
        fs::create_dir_all(&sys_fixups_dir).unwrap();
        fs::write(sys_fixups_dir.join("fixups.toml"), sys_fixups).unwrap();
        let gitignore = Gitignore::empty();
        let fixups = FixupsCache::new(&config, &paths, &gitignore);
        let index = Index::new(&config, &metadata, &fixups).unwrap();

        let sys = &metadata.packages[1];
        let platform: PlatformName = serde_json::from_value(json!(platform)).unwrap();
        assert!(index.compatible_platforms(sys).contains(&platform));
        let build_script = sys
            .targets
            .iter()
            .find(|tgt| tgt.kind_custom_build())
            .unwrap();
        index
            .resolved_deps_for_target(sys, build_script, &platform)
            .any(|dep| dep.package.name == "gen")
    }
}
