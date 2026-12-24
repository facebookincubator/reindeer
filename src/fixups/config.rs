/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::iter;
use std::ops::Range;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use anyhow::Context as _;
use foldhash::HashSet;
use semver::Version;
use semver::VersionReq;
use serde::Deserialize;
use serde::Deserializer;
use serde::de::DeserializeSeed;
use serde::de::Error as _;
use serde::de::MapAccess;
use serde::de::SeqAccess;
use serde::de::Visitor;
use serde::de::value::MapAccessDeserializer;
use serde::de::value::SeqAccessDeserializer;
use serde::de::value::StringDeserializer;
use strum::IntoEnumIterator as _;
use toml::Spanned;
use walkdir::WalkDir;

use crate::buck::RuleRef;
use crate::buck::Visibility;
use crate::config::BuckConfig;
use crate::fixups::buildscript::BuildscriptFixups;
use crate::fixups::buildscript::CxxLibraryFixup;
use crate::fixups::buildscript::ExportedHeaders;
use crate::fixups::buildscript::PrebuiltCxxLibraryFixup;
use crate::glob::TrackedGlobSet;
use crate::path::relative_path;
use crate::platform::PlatformExpr;
use crate::semver_ext;
use crate::unused::UnusedFixups;

/// Top-level fixup config file (correspondins to a fixups.toml)
#[derive(Debug, Default)]
pub struct FixupConfigFile {
    /// Directory that this config was deserialized from.
    pub fixup_dir: PathBuf,
    /// Source text that this config was deserialized from.
    toml: String,

    /// Common config
    pub base: FixupConfig,

    /// Platform-specific configs
    pub platform_fixup: Vec<FixupConfig>,
}

impl FixupConfigFile {
    pub(crate) fn load(fixup_dir: PathBuf) -> anyhow::Result<Self> {
        let fixup_path = fixup_dir.join("fixups.toml");

        let Ok(content) = fs::read_to_string(&fixup_path) else {
            log::debug!("no fixups at {}", fixup_path.display());
            return Ok(FixupConfigFile {
                fixup_dir,
                ..FixupConfigFile::default()
            });
        };

        log::debug!("read fixups from {}", fixup_path.display());
        let visitor = FixupConfigFileVisitor {
            fixup_dir,
            toml: content.clone(),
        };
        let fixup_config = toml::Deserializer::parse(&content)
            .and_then(|de| de.deserialize_map(visitor))
            .with_context(|| format!("Failed to parse {}", fixup_path.display()))?;

        if fixup_config.base.maybe_inapplicable {
            return Err(anyhow::anyhow!(
                "`maybe_inapplicable` is only allowed inside a conditional fixup",
            ))
            .with_context(|| format!("Failed to parse {}", fixup_path.display()));
        }

        for fixup in &fixup_config.platform_fixup {
            if let Some(assert_version) = &fixup.assert_version
                && fixup
                    .platform
                    .eval_only_version(&assert_version.get_ref().0)
                    == Some(false)
            {
                let line = fixup_config.toml[..assert_version.span().start]
                    .split('\n')
                    .count();
                return Err(anyhow::anyhow!(
                    "line {line}: `assert_version = \"{}\"` does not match the cfg of its conditional fixup",
                    assert_version.get_ref().0,
                ))
                .with_context(|| format!("Failed to parse {}", fixup_path.display()));
            }
        }

        for fixup in iter::once(&fixup_config.base).chain(&fixup_config.platform_fixup) {
            if fixup.platform.uses_cfg_other_than_version() && !fixup.resolver.is_empty() {
                return Err(anyhow::Error::msg(
                    "the following fixups are not allowed to be platform-specific: \
                    visibility, \
                    omit_targets, \
                    precise_srcs, \
                    python_ext, \
                    export_sources, \
                    compatible_with, \
                    target_compatible_with, \
                    target_compatible_with_select, \
                    resolver",
                ));
            }

            match fixup {
                FixupConfig {
                    // serde(skip)
                    platform: _,
                    used: _,
                    assert_version_violations: _,
                    evaluated: _,
                    platform_span: _,
                    // Fields that NOT allowed to be platform-specific:
                    visibility: None,
                    omit_targets: None,
                    precise_srcs: None,
                    python_ext: None,
                    export_sources: None,
                    compatible_with: None,
                    target_compatible_with: None,
                    target_compatible_with_select: None,
                    resolver: _,
                    // Fields that are allowed to be platform-specific:
                    maybe_inapplicable: _,
                    error: _,
                    assert_version: _,
                    extra_srcs: _,
                    omit_srcs: _,
                    rustc_flags: _,
                    rustc_flags_select: _,
                    cfgs: _,
                    features: _,
                    omit_features: _,
                    extra_deps: _,
                    omit_deps: _,
                    cargo_env: _,
                    overlay: _,
                    link_style: _,
                    preferred_linkage: _,
                    linker_flags: _,
                    env: _,
                    buildscript: _,
                    cxx_library: _,
                    prebuilt_cxx_library: _,
                    extra_mapped_srcs: _,
                } => {}
                _ => {
                    if fixup.platform.uses_cfg_other_than_version() {
                        return Err(anyhow::Error::msg(
                            "the following fixups are not allowed to be platform-specific: \
                            visibility, \
                            omit_targets, \
                            precise_srcs, \
                            python_ext, \
                            export_sources, \
                            compatible_with, \
                            target_compatible_with, \
                            target_compatible_with_select, \
                            resolver",
                        ));
                    }
                }
            }
        }

        Ok(fixup_config)
    }

    /// The `precise_srcs` setting for a version of the crate, if it has one.
    /// Unlike `Fixups::precise_srcs`, this does not mark any fixups as used.
    pub(crate) fn precise_srcs(&self, version: &Version) -> Option<bool> {
        iter::once(&self.base)
            .chain(
                self.platform_fixup
                    .iter()
                    .filter(|fixup| fixup.platform.eval_only_version(version) == Some(true)),
            )
            .filter_map(|fixup| fixup.precise_srcs)
            .last()
    }

    /// Line number and message of every `error` fixup that applied to some
    /// version of the crate, and of every `assert_version` violated by a
    /// version of the crate that the fixup applied to.
    pub fn applied_errors(&self) -> impl Iterator<Item = (usize, String)> {
        let line = |offset: usize| self.toml[..offset].split('\n').count();
        iter::once(&self.base)
            .chain(&self.platform_fixup)
            .flat_map(move |fixup| {
                let error = fixup
                    .error
                    .as_ref()
                    .filter(|_| fixup.used.load(Ordering::Relaxed))
                    .map(|error| (line(error.span().start), error.get_ref().clone()));
                let violations: Vec<_> = match &fixup.assert_version {
                    Some(assert_version) => fixup
                        .assert_version_violations
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .iter()
                        .map(|version| {
                            (
                                line(assert_version.span().start),
                                format!(
                                    "fixup applies to version {version}, which is not assert_version {}",
                                    assert_version.get_ref().0,
                                ),
                            )
                        })
                        .collect(),
                    None => Vec::new(),
                };
                error.into_iter().chain(violations)
            })
    }

    pub fn collect_unused(
        &self,
        pkg: &str,
        public_versions: &HashSet<&Version>,
        locked_versions: &HashSet<&Version>,
        unused: &mut UnusedFixups,
    ) {
        for fixup in &self.platform_fixup {
            if fixup.evaluated.load(Ordering::Relaxed)
                && !fixup.used.load(Ordering::Relaxed)
                && !fixup.maybe_inapplicable
                && fixup.error.is_none()
                && !fixup.resolver_applies_to_any(locked_versions)
            {
                let span = &fixup.platform_span;
                unused.conditionals.insert(
                    (pkg.to_owned(), span.start),
                    (
                        self.toml[..span.start].split('\n').count(),
                        self.toml[span.clone()].to_owned(),
                    ),
                );
            }
        }

        for fixup in iter::once(&self.base).chain(&self.platform_fixup) {
            if let Some(span) = &fixup.buildscript.span {
                if fixup.used.load(Ordering::Relaxed)
                    && !fixup.buildscript.used.load(Ordering::Relaxed)
                {
                    unused.buildscripts.insert(
                        (pkg.to_owned(), span.start),
                        self.toml[..span.start].split('\n').count(),
                    );
                }
            }

            if let Some(visibility) = &fixup.visibility {
                let applies_to_any_public_version = public_versions.iter().any(|&version| {
                    matches!(fixup.platform.eval_only_version(version), Some(true))
                });
                if !applies_to_any_public_version {
                    let span = visibility.span();
                    unused.visibilities.insert(
                        (pkg.to_owned(), span.start),
                        self.toml[..span.start].split('\n').count(),
                    );
                }
            }
        }

        let mut collect =
            |globset: &TrackedGlobSet| globset.collect_unused_globs(unused, pkg, &self.toml);

        for fixup in iter::once(&self.base).chain(&self.platform_fixup) {
            if fixup.used.load(Ordering::Relaxed) {
                if let Some(export_sources) = &fixup.export_sources {
                    collect(&export_sources.srcs);
                    collect(&export_sources.exclude)
                }
                collect(&fixup.extra_srcs);
                collect(&fixup.omit_srcs);
                if fixup.buildscript.used.load(Ordering::Relaxed) {
                    collect(&fixup.buildscript.build.extra_srcs);
                }
                for cxx_library in &fixup.cxx_library {
                    collect(&cxx_library.srcs);
                    collect(&cxx_library.headers);
                    if let ExportedHeaders::Set(exported_headers) = &cxx_library.exported_headers {
                        collect(exported_headers);
                    }
                    collect(&cxx_library.exclude);
                }
                for prebuilt_cxx_library in &fixup.prebuilt_cxx_library {
                    collect(&prebuilt_cxx_library.static_libs);
                }
            }
        }
    }

    pub(crate) fn resolver_fixups_for_version(
        &self,
        version: &Version,
    ) -> BTreeMap<String, ResolverDependencyFixup> {
        let mut dependencies = self.base.resolver.dependencies.clone();
        for fixup in &self.platform_fixup {
            if matches!(fixup.platform.eval_only_version(version), Some(true)) {
                dependencies.extend(fixup.resolver.dependencies.clone());
            }
        }
        dependencies
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportSources {
    /// Suffix for the rule name
    pub name: String,
    /// Src globs rooted in manifest dir for package
    pub srcs: TrackedGlobSet,
    /// Globs to exclude from srcs, rooted in manifest dir for package
    #[serde(default)]
    pub exclude: TrackedGlobSet,
    /// Visibility for the rule
    pub visibility: Visibility,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResolverFixups {
    #[serde(default)]
    pub(crate) dependencies: BTreeMap<String, ResolverDependencyFixup>,
}

impl FixupConfig {
    /// Whether this fixup has resolver fixups that the resolver would have
    /// applied to one of the given versions. The package might never be
    /// buckified in those versions, for example a build dependency of a package
    /// with `buildscript.run = false`, so `used` does not reflect this.
    fn resolver_applies_to_any(&self, versions: &HashSet<&Version>) -> bool {
        !self.resolver.is_empty()
            && versions
                .iter()
                .any(|&version| self.platform.eval_only_version(version) == Some(true))
    }

    pub(crate) fn mark_used(&self, version: &Version) {
        self.used.store(true, Ordering::Relaxed);
        if let Some(assert_version) = &self.assert_version
            && assert_version.get_ref().0 != *version
        {
            self.assert_version_violations
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(version.clone());
        }
    }
}

#[derive(Debug)]
pub struct AssertVersion(Version);

impl<'de> Deserialize<'de> for AssertVersion {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let string = String::deserialize(deserializer)?;
        if let Some(version) = string.strip_prefix('=') {
            return Err(D::Error::custom(format!(
                "`assert_version` takes an exact version, not a version requirement; write \"{}\"",
                version.trim_start(),
            )));
        }
        string.parse().map(AssertVersion).map_err(D::Error::custom)
    }
}

impl ResolverFixups {
    fn is_empty(&self) -> bool {
        self.dependencies.is_empty()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResolverDependencyFixup {
    #[serde(deserialize_with = "deserialize_narrow_to")]
    pub(crate) narrow_to: VersionReq,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct FixupConfig {
    /// Cfg expression determining what platforms this fixup applies to.
    #[serde(skip)]
    pub platform: PlatformExpr,
    /// Whether there exists any crate version that this fixup has been applied to.
    #[serde(skip)]
    pub used: AtomicBool,
    /// Crate versions that this fixup has been applied to which differ from
    /// `assert_version`.
    #[serde(skip)]
    assert_version_violations: Mutex<BTreeSet<Version>>,
    /// Whether `platform` has been evaluated against any crate version.
    #[serde(skip)]
    pub evaluated: AtomicBool,
    /// Location of the `cfg(...)` key in the fixups.toml source text.
    #[serde(skip)]
    pub platform_span: Range<usize>,

    /// Limit an exposed crate's `alias`'s `visibility` to this.
    /// This only has an effect for top-level crates. Exposed crates
    /// by default get `visibility = ["PUBLIC"]`. Sometimes you want to
    /// discourage use of some crate by limiting its visibility.
    pub visibility: Option<Spanned<Visibility>>,

    /// Omit a target
    pub omit_targets: Option<BTreeSet<String>>,

    /// Skip precise srcs detection and fallback to `**/*.rs`.
    /// Overrides the global config `precise_srcs` for this crate.
    /// This is useful for pathologically large crates where
    /// src detection dominates buckification (e.g. the `windows` crate).
    pub precise_srcs: Option<bool>,

    /// If the crate is generating a cdylib which is intended to be
    /// a Python extension module, set this to give the module name.
    /// This is passed as a `python_ext` parameter on the `rust_library`
    /// rule so it can be mapped to the right underlying rule.
    pub python_ext: Option<String>,

    /// Make the crate sources available through a `filegroup`.
    /// This is useful for manually handling build scripts.
    pub export_sources: Option<ExportSources>,

    /// Platform compatibility. The same value will apply to the library and all
    /// binary targets contained in the same package.
    pub compatible_with: Option<Vec<RuleRef>>,
    pub target_compatible_with: Option<Vec<RuleRef>>,

    /// Select logic for target_compatible_with
    pub target_compatible_with_select: Option<Vec<BTreeMap<String, Vec<RuleRef>>>>,

    /// Narrow ambiguous dependency requirements during deterministic Cargo resolution.
    #[serde(default)]
    pub(crate) resolver: ResolverFixups,

    /// Suppress the error for a conditional fixup whose cfg is evaluated but
    /// never true for any version or platform of the crate.
    #[serde(default)]
    pub maybe_inapplicable: bool,

    /// Fail buckification if this fixup applies to any version of the crate
    /// on any platform.
    pub error: Option<Spanned<String>>,

    /// Fail buckification if this fixup applies to any version of the crate
    /// other than this exact one.
    pub assert_version: Option<Spanned<AssertVersion>>,

    /// Extra src globs, rooted in manifest dir for package
    #[serde(default)]
    pub extra_srcs: TrackedGlobSet,
    /// Globs to exclude from srcs, rooted in manifest dir for package
    #[serde(default)]
    pub omit_srcs: TrackedGlobSet,
    /// Extra flags for rustc
    #[serde(default)]
    pub rustc_flags: Vec<String>,
    /// Select logic for rustc_flags
    #[serde(default)]
    pub rustc_flags_select: Vec<BTreeMap<String, Vec<String>>>,
    /// Extra configs
    #[serde(default)]
    pub cfgs: BTreeSet<String>,
    /// Extra features
    #[serde(default)]
    pub features: BTreeSet<String>,
    /// Features to forcibly omit. This doesn't change dependency
    /// resolution, just what the targets are compiled with.
    #[serde(default)]
    pub omit_features: BTreeSet<String>,
    /// Additional Buck dependencies
    #[serde(default)]
    pub extra_deps: BTreeSet<String>,
    /// Omit Cargo dependencies - just bare crate name
    #[serde(default)]
    pub omit_deps: BTreeSet<String>,
    /// Add Cargo environment.
    /// `true` means add all Cargo environment variables.
    /// `false` means add none.
    /// A list of environment variables names adds only those.
    pub cargo_env: Option<CargoEnvs>,
    /// Path relative to fixups_dir with overlay filesystem
    /// Files in overlay logically add to or replace files in
    /// manifest dir, and therefore have the same directory
    /// structure.
    pub overlay: Option<PathBuf>,
    /// Rust binary link style (how dependencies should be linked)
    pub link_style: Option<String>,
    /// Rust library preferred linkage (how dependents should link you)
    pub preferred_linkage: Option<String>,
    /// Extra flags for linker
    #[serde(default)]
    pub linker_flags: Vec<String>,

    // Table/map-like values must come after everything else
    /// Additional env variables
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// How to handle a build-script, if present
    #[serde(default)]
    pub buildscript: BuildscriptFixups,
    // Compile and link some C++ source code
    #[serde(default)]
    pub cxx_library: Vec<CxxLibraryFixup>,
    // Link .o or .obj or .lib file
    #[serde(default)]
    pub prebuilt_cxx_library: Vec<PrebuiltCxxLibraryFixup>,
    /// Extra mapped srcs
    #[serde(default)]
    pub extra_mapped_srcs: BTreeMap<String, PathBuf>,
}

impl FixupConfig {
    /// Return set of overlay files, relative to the overlay dir (and therefore
    /// relative to manifest dir).
    pub fn overlay_files(&self, fixup_dir: &Path, buck_config: &BuckConfig) -> HashSet<PathBuf> {
        match &self.overlay {
            Some(overlay) => {
                let overlay_dir = fixup_dir.join(overlay);
                WalkDir::new(&overlay_dir)
                    .into_iter()
                    .filter_map(|ent| ent.ok())
                    .filter(|ent| {
                        *ent.file_name() != **buck_config.file_name && ent.path().is_file()
                    })
                    .map(|ent| relative_path(&overlay_dir, ent.path()))
                    .collect()
            }
            None => HashSet::default(),
        }
    }

    /// Returns set of files that are provided either by an overlay or by mapped
    /// srcs.
    pub fn overlay_and_mapped_files(
        &self,
        fixup_dir: &Path,
        buck_config: &BuckConfig,
    ) -> HashSet<PathBuf> {
        let mut files = self.overlay_files(fixup_dir, buck_config);
        files.extend(self.extra_mapped_srcs.values().map(PathBuf::clone));
        files
    }
}

/// `cargo_env` selection.
///
/// Deserializes from `true`, `false` or `["CARGO_MANIFEST_DIR", ...]`.
#[derive(Debug, Clone)]
pub enum CargoEnvs {
    All,
    Some(BTreeSet<CargoEnv>),
}

impl Default for CargoEnvs {
    fn default() -> Self {
        CargoEnvs::Some(BTreeSet::new())
    }
}

/// Supported Cargo environment variable names.
// https://github.com/rust-lang/cargo/blob/0.72.1/src/cargo/core/compiler/compilation.rs#L315-L350
#[derive(
    Debug,
    Clone,
    Copy,
    PartialOrd,
    Ord,
    PartialEq,
    Eq,
    Hash,
    Deserialize,
    strum::Display,
    strum::EnumIter
)]
#[allow(non_camel_case_types)]
pub enum CargoEnv {
    CARGO_BIN_NAME,
    CARGO_CRATE_NAME,
    CARGO_MANIFEST_DIR,
    CARGO_MANIFEST_LINKS,
    CARGO_PKG_AUTHORS,
    CARGO_PKG_DESCRIPTION,
    CARGO_PKG_HOMEPAGE,
    CARGO_PKG_NAME,
    CARGO_PKG_README,
    CARGO_PKG_REPOSITORY,
    CARGO_PKG_RUST_VERSION,
    CARGO_PKG_VERSION,
    CARGO_PKG_VERSION_MAJOR,
    CARGO_PKG_VERSION_MINOR,
    CARGO_PKG_VERSION_PATCH,
    CARGO_PKG_VERSION_PRE,
}

pub enum CargoEnvPurpose {
    BuildOnly,
    RunOnly,
    BuildAndRun,
}

impl CargoEnv {
    pub fn purpose(&self) -> CargoEnvPurpose {
        match self {
            // Set for compilation only, not build script execution
            CargoEnv::CARGO_BIN_NAME | CargoEnv::CARGO_CRATE_NAME => CargoEnvPurpose::BuildOnly,
            // For execution, controlled by prelude//rust/tools/buildscript_run.py
            CargoEnv::CARGO_MANIFEST_DIR => CargoEnvPurpose::BuildOnly,
            // Controlled by prelude//rust/cargo_buildscript.bzl
            CargoEnv::CARGO_PKG_NAME | CargoEnv::CARGO_PKG_VERSION => CargoEnvPurpose::BuildOnly,
            // Set for build script execution only, not compilation
            CargoEnv::CARGO_MANIFEST_LINKS => CargoEnvPurpose::RunOnly,
            // Set for both
            CargoEnv::CARGO_PKG_AUTHORS
            | CargoEnv::CARGO_PKG_DESCRIPTION
            | CargoEnv::CARGO_PKG_HOMEPAGE
            | CargoEnv::CARGO_PKG_README
            | CargoEnv::CARGO_PKG_REPOSITORY
            | CargoEnv::CARGO_PKG_RUST_VERSION
            | CargoEnv::CARGO_PKG_VERSION_MAJOR
            | CargoEnv::CARGO_PKG_VERSION_MINOR
            | CargoEnv::CARGO_PKG_VERSION_PATCH
            | CargoEnv::CARGO_PKG_VERSION_PRE => CargoEnvPurpose::BuildAndRun,
        }
    }
}

impl CargoEnvs {
    pub fn iter(&self) -> Box<dyn Iterator<Item = CargoEnv> + '_> {
        match self {
            CargoEnvs::All => Box::new(CargoEnv::iter()),
            CargoEnvs::Some(envs) => Box::new(envs.iter().cloned()),
        }
    }
}

struct CargoEnvsVisitor;

impl<'de> Visitor<'de> for CargoEnvsVisitor {
    type Value = CargoEnvs;

    fn expecting(&self, fmt: &mut fmt::Formatter) -> fmt::Result {
        fmt.write_str("bool or list containing any of ")?;
        let mut envs = CargoEnv::iter();
        if let Some(first) = envs.next() {
            write!(fmt, "`{}`", first)?;
            for env in envs {
                write!(fmt, ", `{}`", env)?;
            }
        }
        Ok(())
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        if value {
            Ok(CargoEnvs::All)
        } else {
            Ok(CargoEnvs::Some(BTreeSet::new()))
        }
    }

    fn visit_seq<A>(self, seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let de = SeqAccessDeserializer::new(seq);
        Ok(CargoEnvs::Some(Deserialize::deserialize(de)?))
    }
}

impl<'de> Deserialize<'de> for CargoEnvs {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(CargoEnvsVisitor)
    }
}

struct FixupConfigFileVisitor {
    fixup_dir: PathBuf,
    toml: String,
}

impl<'de> Visitor<'de> for FixupConfigFileVisitor {
    type Value = FixupConfigFile;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("struct FixupConfigFile")
    }

    fn visit_map<M>(self, map: M) -> Result<Self::Value, M::Error>
    where
        M: MapAccess<'de>,
    {
        struct FixupsMap<M> {
            map: M,
            platform_fixup: Vec<FixupConfig>,
        }

        impl<'de, M> MapAccess<'de> for &mut FixupsMap<M>
        where
            M: MapAccess<'de>,
        {
            type Error = M::Error;

            fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, Self::Error>
            where
                K: DeserializeSeed<'de>,
            {
                while let Some(field) = self.map.next_key::<Spanned<String>>()? {
                    if field.get_ref().starts_with("cfg(") {
                        self.platform_fixup.push(FixupConfig {
                            platform: PlatformExpr::parse(field.get_ref())
                                .map_err(M::Error::custom)?,
                            platform_span: field.span(),
                            ..self.map.next_value()?
                        });
                    } else {
                        let field = field.into_inner();
                        return seed.deserialize(StringDeserializer::new(field)).map(Some);
                    }
                }
                Ok(None)
            }

            fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, Self::Error>
            where
                V: DeserializeSeed<'de>,
            {
                self.map.next_value_seed(seed)
            }
        }

        let mut fields = FixupsMap {
            map,
            platform_fixup: Vec::new(),
        };

        let de = MapAccessDeserializer::new(&mut fields);
        let base = FixupConfig::deserialize(de)?;

        Ok(FixupConfigFile {
            fixup_dir: self.fixup_dir,
            toml: self.toml,
            base,
            platform_fixup: fields.platform_fixup,
        })
    }
}

fn deserialize_narrow_to<'de, D>(deserializer: D) -> Result<VersionReq, D::Error>
where
    D: Deserializer<'de>,
{
    struct NarrowToVisitor;

    impl<'de> Visitor<'de> for NarrowToVisitor {
        type Value = VersionReq;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("semver version")
        }

        fn visit_str<E>(self, string: &str) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            let req = string.parse().map_err(E::custom)?;
            if semver_ext::version_req_is_broad(&req) {
                let bounds = semver_ext::version_req_bounds(&req)
                    .expect("unsatisfiable version req is not broad");
                Err(E::custom(format!(
                    "broad version range is not allowed in `narrow_to`; use a single semver range like \"{}\"",
                    semver_ext::example_compatibility_lane_for_error_message(&bounds),
                )))
            } else {
                Ok(req)
            }
        }
    }

    deserializer.deserialize_str(NarrowToVisitor)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::Ordering;

    use foldhash::HashSet;
    use semver::Version;
    use semver::VersionReq;

    use super::FixupConfigFile;
    use crate::unused::UnusedFixups;

    #[test]
    fn test_parse_resolver_dependency_fixup() {
        let tempdir = tempfile::tempdir().unwrap();
        fs::write(
            tempdir.path().join("fixups.toml"),
            r#"
# 0.11 currently fails to build.
[resolver.dependencies.alpha]
narrow_to = "^0.10"
"#,
        )
        .unwrap();

        let config = FixupConfigFile::load(tempdir.path().to_owned()).unwrap();
        let resolver_fixups = config.resolver_fixups_for_version(&Version::parse("1.0.0").unwrap());

        assert_eq!(resolver_fixups.len(), 1);
        assert_eq!(
            resolver_fixups["alpha"].narrow_to,
            VersionReq::parse("^0.10").unwrap()
        );
    }

    #[test]
    fn test_parse_resolver_dependency_fixup_accepts_default_caret() {
        let tempdir = tempfile::tempdir().unwrap();
        fs::write(
            tempdir.path().join("fixups.toml"),
            r#"
[resolver.dependencies.alpha]
narrow_to = "0.10"
"#,
        )
        .unwrap();

        let config = FixupConfigFile::load(tempdir.path().to_owned()).unwrap();
        let resolver_fixups = config.resolver_fixups_for_version(&Version::parse("1.0.0").unwrap());

        assert_eq!(
            resolver_fixups["alpha"].narrow_to,
            VersionReq::parse("^0.10").unwrap()
        );
    }

    #[test]
    fn test_platform_specific_resolver_dependency_fixup_is_rejected() {
        let tempdir = tempfile::tempdir().unwrap();
        fs::write(
            tempdir.path().join("fixups.toml"),
            r#"
["cfg(unix)".resolver.dependencies.alpha]
narrow_to = "^0.10"
"#,
        )
        .unwrap();

        let err = FixupConfigFile::load(tempdir.path().to_owned()).unwrap_err();

        assert!(
            err.to_string()
                .contains("fixups are not allowed to be platform-specific")
        );
    }

    #[test]
    fn test_unused_conditional_fixup() {
        let tempdir = tempfile::tempdir().unwrap();
        fs::write(
            tempdir.path().join("fixups.toml"),
            r#"
['cfg(version = "=1.0.0")']
cfgs = ["evaluated_and_matched"]

['cfg(version = "=2.0.0")']
cfgs = ["evaluated_never_matched"]

['cfg(version = "=3.0.0")']
cfgs = ["never_evaluated"]

['cfg(version = "<0.5")']
cfgs = ["maybe_inapplicable"]
maybe_inapplicable = true

['cfg(version = "<0.4")']
error = "implicitly maybe inapplicable"
"#,
        )
        .unwrap();

        let config = FixupConfigFile::load(tempdir.path().to_owned()).unwrap();
        let [
            matched,
            unmatched,
            _never_evaluated,
            maybe_inapplicable,
            error,
        ] = &config.platform_fixup[..]
        else {
            panic!("expected 5 conditional fixups");
        };
        matched.evaluated.store(true, Ordering::Relaxed);
        matched.used.store(true, Ordering::Relaxed);
        for fixup in [unmatched, maybe_inapplicable, error] {
            fixup.evaluated.store(true, Ordering::Relaxed);
        }

        let mut unused = UnusedFixups::new();
        config.collect_unused("pkg", &HashSet::default(), &HashSet::default(), &mut unused);

        let conditionals: Vec<_> = unused.conditionals.values().collect();
        assert_eq!(
            conditionals,
            [&(5, r#"'cfg(version = "=2.0.0")'"#.to_owned())],
            "only the section that was evaluated but never matched, and is not marked maybe_inapplicable or error, is unused",
        );
    }

    #[test]
    fn test_conditional_resolver_fixup_used_by_locked_version() {
        let tempdir = tempfile::tempdir().unwrap();
        fs::write(
            tempdir.path().join("fixups.toml"),
            r#"
['cfg(version = "3")'.resolver.dependencies]
chrono.narrow_to = "0.4"

['cfg(version = "4")'.resolver.dependencies]
chrono.narrow_to = "0.4"
"#,
        )
        .unwrap();

        let config = FixupConfigFile::load(tempdir.path().to_owned()).unwrap();
        for fixup in &config.platform_fixup {
            fixup.evaluated.store(true, Ordering::Relaxed);
        }

        let locked_version = Version::new(3, 2, 0);
        let locked_versions = HashSet::from_iter([&locked_version]);
        let mut unused = UnusedFixups::new();
        config.collect_unused("pkg", &HashSet::default(), &locked_versions, &mut unused);

        let conditionals: Vec<_> = unused.conditionals.values().collect();
        assert_eq!(
            conditionals,
            [&(5, r#"'cfg(version = "4")'"#.to_owned())],
            "a resolver fixup matching a locked version is used even if that version is never buckified",
        );
    }

    #[test]
    fn test_maybe_inapplicable_outside_conditional_is_rejected() {
        let tempdir = tempfile::tempdir().unwrap();
        fs::write(
            tempdir.path().join("fixups.toml"),
            "maybe_inapplicable = true\n",
        )
        .unwrap();

        let err = FixupConfigFile::load(tempdir.path().to_owned()).unwrap_err();

        assert!(
            format!("{err:#}").contains("only allowed inside a conditional fixup"),
            "unexpected error: {err:#}",
        );
    }

    #[test]
    fn test_applied_errors() {
        let tempdir = tempfile::tempdir().unwrap();
        fs::write(
            tempdir.path().join("fixups.toml"),
            r#"
['cfg(version = "<0.62")']
error = "Old bindgen is incompatible with LLVM 16+"

['cfg(version = "<0.50")']
error = "Not applied"
"#,
        )
        .unwrap();

        let config = FixupConfigFile::load(tempdir.path().to_owned()).unwrap();
        config.platform_fixup[0].used.store(true, Ordering::Relaxed);

        let errors: Vec<_> = config.applied_errors().collect();
        assert_eq!(
            errors,
            [(3, "Old bindgen is incompatible with LLVM 16+".to_owned())],
            "only the error fixup that was applied is reported, at the line of its `error` key",
        );
    }

    #[test]
    fn test_applied_unconditional_error() {
        let tempdir = tempfile::tempdir().unwrap();
        fs::write(
            tempdir.path().join("fixups.toml"),
            "\nerror = \"Do not add this crate\"\n",
        )
        .unwrap();

        let config = FixupConfigFile::load(tempdir.path().to_owned()).unwrap();
        assert_eq!(
            config.applied_errors().count(),
            0,
            "error is not reported for a crate that was never buckified",
        );

        config.base.used.store(true, Ordering::Relaxed);
        let errors: Vec<_> = config.applied_errors().collect();
        assert_eq!(errors, [(2, "Do not add this crate".to_owned())]);
    }

    #[test]
    fn test_assert_version() {
        let tempdir = tempfile::tempdir().unwrap();
        fs::write(
            tempdir.path().join("fixups.toml"),
            r#"
['cfg(version = "43")']
maybe_inapplicable = true
assert_version = "43.0.2"
"#,
        )
        .unwrap();

        let config = FixupConfigFile::load(tempdir.path().to_owned()).unwrap();
        let fixup = &config.platform_fixup[0];

        fixup.mark_used(&Version::new(43, 0, 2));
        assert_eq!(
            config.applied_errors().count(),
            0,
            "no error when the fixup applies only to the asserted version",
        );

        fixup.mark_used(&Version::new(43, 0, 3));
        let errors: Vec<_> = config.applied_errors().collect();
        assert_eq!(
            errors,
            [(
                4,
                "fixup applies to version 43.0.3, which is not assert_version 43.0.2".to_owned(),
            )],
            "error at the line of `assert_version` for the version that differs from it",
        );
    }

    #[test]
    fn test_unconditional_assert_version() {
        let tempdir = tempfile::tempdir().unwrap();
        fs::write(
            tempdir.path().join("fixups.toml"),
            "assert_version = \"1.2.3\"\n",
        )
        .unwrap();

        let config = FixupConfigFile::load(tempdir.path().to_owned()).unwrap();
        config.base.mark_used(&Version::new(1, 2, 3));
        assert_eq!(config.applied_errors().count(), 0);

        config.base.mark_used(&Version::new(1, 2, 4));
        let errors: Vec<_> = config.applied_errors().collect();
        assert_eq!(
            errors,
            [(
                1,
                "fixup applies to version 1.2.4, which is not assert_version 1.2.3".to_owned(),
            )],
        );
    }

    #[test]
    fn test_assert_version_outside_cfg_is_rejected() {
        let tempdir = tempfile::tempdir().unwrap();
        fs::write(
            tempdir.path().join("fixups.toml"),
            r#"
['cfg(version = "43")']
assert_version = "44.0.2"
"#,
        )
        .unwrap();

        let err = FixupConfigFile::load(tempdir.path().to_owned()).unwrap_err();

        assert!(
            format!("{err:#}").contains(
                "line 3: `assert_version = \"44.0.2\"` does not match the cfg of its conditional fixup",
            ),
            "unexpected error: {err:#}",
        );
    }

    #[test]
    fn test_assert_version_with_platform_cfg() {
        let tempdir = tempfile::tempdir().unwrap();
        fs::write(
            tempdir.path().join("fixups.toml"),
            r#"
['cfg(all(version = "43", target_os = "linux"))']
assert_version = "43.0.2"
"#,
        )
        .unwrap();

        FixupConfigFile::load(tempdir.path().to_owned())
            .expect("platform-specific cfg is not checked against assert_version at load");
    }

    #[test]
    fn test_assert_version_requirement_is_rejected() {
        let tempdir = tempfile::tempdir().unwrap();
        fs::write(
            tempdir.path().join("fixups.toml"),
            r#"
['cfg(version = "43")']
assert_version = "=43.0.2"
"#,
        )
        .unwrap();

        let err = FixupConfigFile::load(tempdir.path().to_owned()).unwrap_err();

        assert!(
            format!("{err:#}").contains(
                "`assert_version` takes an exact version, not a version requirement; write \"43.0.2\"",
            ),
            "unexpected error: {err:#}",
        );
    }
}
