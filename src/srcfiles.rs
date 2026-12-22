/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Search source files used to compile a Rust crate.
//!
//! This follows the Rust Reference book on [Modules] and takes some
//! liberties to parse certain well-known macros like `cfg_if`.
//!
//! [Modules]: https://doc.rust-lang.org/reference/items/modules.html

use std::error::Error as StdError;
use std::fmt;
use std::fs;
use std::io;
use std::io::Read as _;
use std::path::Path;
use std::path::PathBuf;

use foldhash::HashSet;
use proc_macro2::TokenStream;
use proc_macro2::TokenTree;
use syn::Token;
use syn::ext::IdentExt as _;
use syn::visit;
use syn::visit::Visit;

use crate::path::normalized_extend_path;

mod kw {
    syn::custom_keyword!(concat);
    syn::custom_keyword!(env);
}

#[allow(dead_code)]
#[derive(Debug)]
pub struct Error {
    path: PathBuf,
    kind: ErrorKind,
}

#[derive(Debug)]
pub enum ErrorKind {
    FileError {
        #[allow(dead_code)]
        source_path: PathBuf,
        source: io::Error,
    },
    IncludeNotFound {
        #[allow(dead_code)]
        source_path: PathBuf,
    },
    ModuleNotFound {
        #[allow(dead_code)]
        default_path: PathBuf,
        #[allow(dead_code)]
        secondary_path: Option<PathBuf>,
    },
    ParserError {
        #[allow(dead_code)]
        source_path: PathBuf,
        source: syn::Error,
        #[allow(dead_code)]
        line: usize,
    },
}

impl Error {
    /// Whether this error means the scan missed source files that exist.
    /// A missing include does not: the tree does not hold that file, so no
    /// glob can supply it, and treating it as incomplete would stage a
    /// crate's whole test tree over one absent fixture.
    pub fn misses_sources(&self) -> bool {
        !matches!(self.kind, ErrorKind::IncludeNotFound { .. })
    }

    fn new(path: impl Into<PathBuf>, kind: ErrorKind) -> Self {
        Error {
            path: path.into(),
            kind,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self, f)
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self.kind {
            ErrorKind::FileError { ref source, .. } => Some(source),
            ErrorKind::IncludeNotFound { .. } => None,
            ErrorKind::ModuleNotFound { .. } => None,
            ErrorKind::ParserError { ref source, .. } => Some(source),
        }
    }
}

pub fn crate_srcfiles(manifest_dir: &Path, crate_root: &Path) -> Sources {
    let mut sources = Sources {
        files: HashSet::default(),
        errors: vec![],
    };

    let mod_rs = ModRs::Yes; // Entry files are presumed to be "mod-rs" files.

    SourceFinder {
        manifest_dir,
        current: crate_root,
        sources: &mut sources,
        mod_ancestors: vec![],
        mod_rs,
    }
    .parse_and_visit_source_file(crate_root, mod_rs);

    sources
}

#[derive(Debug)]
pub struct Sources {
    pub files: HashSet<PathBuf>,
    pub errors: Vec<Error>,
}

#[derive(Copy, Clone, Debug)]
enum ModRs {
    Yes,
    Auto,
}

#[derive(Debug)]
struct SourceFinder<'s> {
    manifest_dir: &'s Path,
    current: &'s Path,
    sources: &'s mut Sources,
    mod_ancestors: Vec<String>,
    mod_rs: ModRs,
}

impl SourceFinder<'_> {
    fn mod_parent_dir(&self) -> PathBuf {
        let is_mod_rs = match self.mod_rs {
            ModRs::Yes => true,
            ModRs::Auto => match self.current.file_name() {
                Some(x) => x == "lib.rs" || x == "main.rs" || x == "mod.rs",
                None => false,
            },
        };
        if is_mod_rs {
            parent_dir(self.current).to_owned()
        } else {
            self.current.with_extension("")
        }
    }

    fn visit_cfg_if(&mut self, node: &CfgIf) {
        self.visit_block(&node.then_branch);
        match node.else_branch.as_deref() {
            Some(CfgExpr::Block(block)) => self.visit_block(block),
            Some(CfgExpr::If(cfg_if)) => self.visit_cfg_if(cfg_if),
            None => {}
        }
    }

    fn collect_relative_path(
        &mut self,
        path: &IncludePath,
        include: bool,
    ) -> Result<(), ErrorKind> {
        let source_path = match path {
            IncludePath::RelativeToCurrent(path) => {
                let mut p = parent_dir(self.current).to_owned();
                normalized_extend_path(&mut p, path);
                p
            }
            IncludePath::RelativeToManifestDir(path) => {
                let mut p = self.manifest_dir.to_owned();
                normalized_extend_path(&mut p, path.trim_start_matches('/'));
                p
            }
        };
        if self.sources.files.contains(&source_path) {
            return Ok(());
        }
        match fs::File::open(&source_path) {
            Ok(mut file) => {
                self.sources.files.insert(source_path.clone());
                if !include {
                    return Ok(());
                }
                let mut content = String::new();
                match file.read_to_string(&mut content) {
                    Ok(_) => {
                        let mut source_finder = SourceFinder {
                            manifest_dir: self.manifest_dir,
                            current: &source_path,
                            sources: self.sources,
                            mod_ancestors: self.mod_ancestors.clone(),
                            mod_rs: ModRs::Yes,
                        };
                        if let Ok(ast) = syn::parse_file(&content) {
                            source_finder.visit_file(&ast);
                        } else if let Ok(ast) = syn::parse_str::<syn::Expr>(&content) {
                            source_finder.visit_expr(&ast);
                        } else {
                            // Ignore.
                        }
                    }
                    Err(err) => {
                        self.sources.errors.push(Error::new(
                            self.current,
                            ErrorKind::FileError {
                                source_path,
                                source: err,
                            },
                        ));
                    }
                }
                Ok(())
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                Err(ErrorKind::IncludeNotFound { source_path })
            }
            Err(err) => Err(ErrorKind::FileError {
                source_path,
                source: err,
            }),
        }
    }

    fn push_error(&mut self, kind: ErrorKind) {
        self.sources.errors.push(Error {
            path: self.current.to_owned(),
            kind,
        });
    }

    /// Returns `true` if something was added to `sources`. In other words,
    /// returns `false` if the source file was not found.
    fn parse_and_visit_source_file(&mut self, source_path: &Path, mod_rs: ModRs) -> bool {
        match fs::read_to_string(source_path) {
            Ok(content) => {
                // rustc does not allow circular modules. But we check for it
                // in case there's a bad package out there.
                if self.sources.files.contains(source_path) {
                    return true;
                }
                self.sources.files.insert(source_path.to_owned());
                match syn::parse_file(&content) {
                    Ok(ast) => {
                        SourceFinder {
                            manifest_dir: self.manifest_dir,
                            current: source_path,
                            sources: self.sources,
                            mod_ancestors: vec![],
                            mod_rs,
                        }
                        .visit_file(&ast);
                    }
                    Err(err) => {
                        self.sources.errors.push(Error::new(
                            self.current,
                            ErrorKind::ParserError {
                                line: err.span().start().line,
                                source_path: source_path.to_owned(),
                                source: err,
                            },
                        ));
                    }
                };
                true
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => false,
            Err(err) => {
                self.sources.errors.push(Error::new(
                    self.current,
                    ErrorKind::FileError {
                        source_path: source_path.to_owned(),
                        source: err,
                    },
                ));
                true
            }
        }
    }

    /// Collect includes nested in a macro syn does not parse, such as
    /// `vec![include_str!("a.txt")]` or an `assert_eq!` around one. The
    /// tokens still name the file literally, so no expansion is needed.
    fn visit_macro_tokens(&mut self, tokens: TokenStream) {
        let tokens = tokens.into_iter().collect::<Vec<_>>();
        for (i, token) in tokens.iter().enumerate() {
            match token {
                TokenTree::Group(group) => self.visit_macro_tokens(group.stream()),
                TokenTree::Ident(ident)
                    if matches!(
                        ident.to_string().as_str(),
                        "include_str" | "include_bytes" | "include"
                    ) =>
                {
                    let Some(TokenTree::Punct(punct)) = tokens.get(i + 1) else {
                        continue;
                    };
                    if punct.as_char() != '!' {
                        continue;
                    }
                    let Some(TokenTree::Group(group)) = tokens.get(i + 2) else {
                        continue;
                    };
                    if let Ok(path) = syn::parse2::<IncludePath>(group.stream()) {
                        // A missing file here does not make the scan
                        // incomplete: the macro may never expand this
                        // branch, and test fixtures behind a disabled
                        // feature often name files a mirrored tree leaves
                        // out, including in Rust an include! pulls in.
                        // Only that kind goes quiet. A module syn cannot
                        // parse or resolve under the included file means
                        // Rust files exist that the scan did not reach, so
                        // those errors stay and the caller adds the glob.
                        let errors = self.sources.errors.len();
                        let result = self.collect_relative_path(&path, ident == "include");
                        let mut added = self.sources.errors.split_off(errors);
                        added.retain(|err| err.misses_sources());
                        self.sources.errors.extend(added);
                        if let Err(err) = result
                            && !matches!(err, ErrorKind::IncludeNotFound { .. })
                        {
                            self.push_error(err);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn parse_debugger_visualizer(&mut self, attrs: &[syn::Attribute]) {
        // Look for #![debugger_visualizer(natvis_file = "...")].
        // https://doc.rust-lang.org/1.91.0/reference/attributes/debugger.html#the-debugger_visualizer-attribute
        for attr in attrs {
            if let syn::Meta::List(meta) = &attr.meta
                && meta.path.is_ident("debugger_visualizer")
            {
                let _ = meta.parse_nested_meta(|nested| {
                    if nested.path.is_ident("natvis_file")
                        || nested.path.is_ident("gdb_script_file")
                    {
                        let lit: syn::LitStr = nested.value()?.parse()?;
                        let include_path = IncludePath::RelativeToCurrent(lit.value());
                        if let Err(err) = self.collect_relative_path(&include_path, false) {
                            self.push_error(err);
                        }
                    }
                    Ok(())
                });
            }
        }
    }
}

fn parent_dir(path: &Path) -> &Path {
    path.parent().unwrap_or(Path::new(".."))
}

fn cfg_test(attrs: &[syn::Attribute]) -> bool {
    // Look for #[cfg(test)] and #[cfg(bench)].
    for attr in attrs {
        let mut is_cfg_test = None;
        if let syn::Meta::List(meta) = &attr.meta
            && meta.path.is_ident("cfg")
            && meta
                .parse_nested_meta(|cfg| {
                    if cfg.path.is_ident("test") || cfg.path.is_ident("bench") {
                        is_cfg_test.get_or_insert(true);
                    } else if cfg.path.is_ident("all") {
                        // Look for #[cfg(all(test, ...))].
                        let _ = cfg.parse_nested_meta(|all| {
                            if all.path.is_ident("test") || all.path.is_ident("bench") {
                                is_cfg_test.get_or_insert(true);
                            } else {
                                ignore_nested_meta(all.input)?;
                            }
                            Ok(())
                        });
                    } else {
                        is_cfg_test = Some(false);
                    }
                    Ok(())
                })
                .is_ok()
            && is_cfg_test == Some(true)
        {
            return true;
        }
    }
    false
}

impl<'ast> Visit<'ast> for SourceFinder<'_> {
    fn visit_file(&mut self, node: &'ast syn::File) {
        self.parse_debugger_visualizer(&node.attrs);
        visit::visit_file(self, node);
    }

    fn visit_item(&mut self, node: &'ast syn::Item) {
        let attrs = match node {
            syn::Item::Const(node) => &*node.attrs,
            syn::Item::Enum(node) => &*node.attrs,
            syn::Item::ExternCrate(node) => &*node.attrs,
            syn::Item::Fn(node) => &*node.attrs,
            syn::Item::ForeignMod(node) => &*node.attrs,
            syn::Item::Impl(node) => &*node.attrs,
            syn::Item::Macro(node) => &*node.attrs,
            syn::Item::Mod(node) => &*node.attrs,
            syn::Item::Static(node) => &*node.attrs,
            syn::Item::Struct(node) => &*node.attrs,
            syn::Item::Trait(node) => &*node.attrs,
            syn::Item::TraitAlias(node) => &*node.attrs,
            syn::Item::Type(node) => &*node.attrs,
            syn::Item::Union(node) => &*node.attrs,
            syn::Item::Use(node) => &*node.attrs,
            syn::Item::Verbatim(_) | _ => &[],
        };
        if !cfg_test(attrs) {
            visit::visit_item(self, node);
        }
    }

    fn visit_expr(&mut self, node: &'ast syn::Expr) {
        let attrs = match node {
            syn::Expr::Array(node) => &*node.attrs,
            syn::Expr::Assign(node) => &*node.attrs,
            syn::Expr::Async(node) => &*node.attrs,
            syn::Expr::Await(node) => &*node.attrs,
            syn::Expr::Binary(node) => &*node.attrs,
            syn::Expr::Block(node) => &*node.attrs,
            syn::Expr::Break(node) => &*node.attrs,
            syn::Expr::Call(node) => &*node.attrs,
            syn::Expr::Cast(node) => &*node.attrs,
            syn::Expr::Closure(node) => &*node.attrs,
            syn::Expr::Const(node) => &*node.attrs,
            syn::Expr::Continue(node) => &*node.attrs,
            syn::Expr::Field(node) => &*node.attrs,
            syn::Expr::ForLoop(node) => &*node.attrs,
            syn::Expr::Group(node) => &*node.attrs,
            syn::Expr::If(node) => &*node.attrs,
            syn::Expr::Index(node) => &*node.attrs,
            syn::Expr::Infer(node) => &*node.attrs,
            syn::Expr::Let(node) => &*node.attrs,
            syn::Expr::Lit(node) => &*node.attrs,
            syn::Expr::Loop(node) => &*node.attrs,
            syn::Expr::Macro(node) => &*node.attrs,
            syn::Expr::Match(node) => &*node.attrs,
            syn::Expr::MethodCall(node) => &*node.attrs,
            syn::Expr::Paren(node) => &*node.attrs,
            syn::Expr::Path(node) => &*node.attrs,
            syn::Expr::Range(node) => &*node.attrs,
            syn::Expr::RawAddr(node) => &*node.attrs,
            syn::Expr::Reference(node) => &*node.attrs,
            syn::Expr::Repeat(node) => &*node.attrs,
            syn::Expr::Return(node) => &*node.attrs,
            syn::Expr::Struct(node) => &*node.attrs,
            syn::Expr::Try(node) => &*node.attrs,
            syn::Expr::TryBlock(node) => &*node.attrs,
            syn::Expr::Tuple(node) => &*node.attrs,
            syn::Expr::Unary(node) => &*node.attrs,
            syn::Expr::Unsafe(node) => &*node.attrs,
            syn::Expr::While(node) => &*node.attrs,
            syn::Expr::Yield(node) => &*node.attrs,
            syn::Expr::Verbatim(_) | _ => &[],
        };
        if !cfg_test(attrs) {
            visit::visit_expr(self, node);
        }
    }

    fn visit_stmt_macro(&mut self, node: &'ast syn::StmtMacro) {
        if !cfg_test(&node.attrs) {
            visit::visit_stmt_macro(self, node);
        }
    }

    fn visit_local(&mut self, node: &'ast syn::Local) {
        if !cfg_test(&node.attrs) {
            visit::visit_local(self, node);
        }
    }

    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        // Look for #[test] and #[bench].
        for attr in &node.attrs {
            if let syn::Meta::Path(path) = &attr.meta
                && (path.is_ident("test") || path.is_ident("bench"))
            {
                return;
            }
        }
        visit::visit_item_fn(self, node);
    }

    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        self.parse_debugger_visualizer(&node.attrs);

        let mut path_attrs = Vec::new();
        let mut has_unconditional_path_attr = false; // #[path = ...]
        let mut has_conditional_path_attr = false; // #[cfg_attr(..., path = ...)]
        for attr in &node.attrs {
            if let syn::Meta::NameValue(meta) = &attr.meta
                && meta.path.is_ident("path")
                && let syn::Expr::Lit(expr) = &meta.value
                && let syn::Lit::Str(lit_str) = &expr.lit
            {
                path_attrs.push(lit_str.value());
                has_unconditional_path_attr = true;
            } else if let syn::Meta::List(meta) = &attr.meta
                && meta.path.is_ident("cfg_attr")
            {
                let mut first = true;
                let _ = meta.parse_nested_meta(|nested| {
                    if first {
                        // Ignore first element, which is the cfg expression.
                        ignore_nested_meta(nested.input)?;
                        first = false;
                    } else {
                        // Parse rest, which are attributes.
                        if nested.path.is_ident("path") {
                            let _: Token![=] = nested.input.parse()?;
                            let lit_str: syn::LitStr = nested.input.parse()?;
                            path_attrs.push(lit_str.value());
                            has_conditional_path_attr = true;
                        } else {
                            ignore_nested_meta(nested.input)?;
                        }
                    }
                    Ok(())
                });
            }
        }

        if node.content.is_some() {
            //
            // mod foo { ... }
            //
            if path_attrs.is_empty() {
                self.mod_ancestors.push(node.ident.unraw().to_string());
                visit::visit_item_mod(self, node);
                self.mod_ancestors.pop();
            }

            //
            // #[path = "..."]
            // mod foo { ... }
            //
            for path_attr in path_attrs {
                let original_mod_rs = self.mod_rs;
                if self.mod_ancestors.is_empty() {
                    self.mod_rs = ModRs::Yes;
                }
                self.mod_ancestors.push(path_attr);
                visit::visit_item_mod(self, node);
                self.mod_ancestors.pop();
                self.mod_rs = original_mod_rs;
            }
        } else {
            //
            // mod foo;
            //
            if !has_unconditional_path_attr {
                let default_path = {
                    let mut p = self.mod_parent_dir();
                    p.extend(self.mod_ancestors.iter());
                    p.push(format!("{}.rs", node.ident.unraw()));
                    p
                };

                if !self.parse_and_visit_source_file(&default_path, ModRs::Auto) {
                    let secondary_path = {
                        let mut p = self.mod_parent_dir();
                        p.extend(self.mod_ancestors.iter());
                        p.push(node.ident.unraw().to_string());
                        p.push("mod.rs");
                        p
                    };

                    if !self.parse_and_visit_source_file(&secondary_path, ModRs::Auto) {
                        if has_conditional_path_attr {
                            // Suppress the error. We cannot know whether at
                            // least one conditional path attr always applies.
                        } else {
                            self.push_error(ErrorKind::ModuleNotFound {
                                default_path,
                                secondary_path: Some(secondary_path),
                            });
                        }
                    }
                }
            }

            //
            // #[path = "..."]
            // mod foo;
            //
            for path_attr in path_attrs {
                let source_path = {
                    let original_mod_rs = self.mod_rs;
                    if self.mod_ancestors.is_empty() {
                        self.mod_rs = ModRs::Yes;
                    }
                    let mut p = self.mod_parent_dir();
                    self.mod_rs = original_mod_rs;
                    p.extend(self.mod_ancestors.iter());
                    normalized_extend_path(&mut p, path_attr);
                    p
                };

                // Files loaded via `#[path = ...]` are treated as "mod-rs" files.
                if !self.parse_and_visit_source_file(&source_path, ModRs::Yes) {
                    self.push_error(ErrorKind::ModuleNotFound {
                        default_path: source_path,
                        secondary_path: None,
                    });
                }
            }
        };
    }

    fn visit_macro(&mut self, node: &'ast syn::Macro) {
        let macro_ident = node.path.segments.last().unwrap().ident.to_string();

        // TODO: Consider parsing the `include` for more modules.
        match macro_ident.as_str() {
            "include_str" | "include_bytes" | "include" => {
                match node.parse_body::<IncludePath>() {
                    Ok(path) => {
                        let include = macro_ident == "include";
                        if let Err(err) = self.collect_relative_path(&path, include) {
                            self.push_error(err);
                        }
                    }
                    Err(_err) => {
                        // Ignore error. This happens for nonstring-literal include:
                        // `include!(concat!(env!("OUT_DIR"), "/generated.rs"));`
                    }
                };
            }
            "cfg_select" => match node.parse_body_with(parse_cfg_select) {
                Ok(cfg_select) => {
                    for stmt in &cfg_select {
                        self.visit_stmt(stmt);
                    }
                }
                Err(err) => {
                    self.push_error(ErrorKind::ParserError {
                        line: err.span().start().line,
                        source_path: self.current.to_owned(),
                        source: err,
                    });
                }
            },
            "cfg_if" => match node.parse_body::<CfgIf>() {
                Ok(cfg_if) => {
                    self.visit_cfg_if(&cfg_if);
                }
                Err(err) => {
                    self.push_error(ErrorKind::ParserError {
                        line: err.span().start().line,
                        source_path: self.current.to_owned(),
                        source: err,
                    });
                }
            },
            _ => self.visit_macro_tokens(node.tokens.clone()),
        };
    }

    fn visit_meta_name_value(&mut self, node: &'ast syn::MetaNameValue) {
        if node.path.is_ident("doc")
            && let syn::Expr::Macro(expr) = &node.value
            && expr.mac.path.segments.last().unwrap().ident == "include_str"
            && let Ok(include_path) = expr.mac.parse_body::<IncludePath>()
        {
            if let Err(_err) = self.collect_relative_path(&include_path, false) {
                // Ignore error. Crates sometimes have:
                //
                //     #[doc = include_str!("../../README.md")]
                //     #[cfg(doctest)]
                //     pub struct ReadmeDoctests;
                //
                // Within a doc attribute, the included file is practically
                // always a Markdown file not a Rust file, so reporting an error
                // here and switching sources to a fallback of "**/*.rs" would
                // not be any more useful.
            }
        }
    }
}

enum IncludePath {
    RelativeToCurrent(String),
    RelativeToManifestDir(String),
}

impl syn::parse::Parse for IncludePath {
    fn parse(input: syn::parse::ParseStream) -> Result<Self, syn::Error> {
        if input.peek(syn::LitStr) {
            let relative_path: syn::LitStr = input.parse()?;
            let _: Option<Token![,]> = input.parse()?;
            Ok(IncludePath::RelativeToCurrent(relative_path.value()))
        } else if input.peek(kw::concat) {
            // `concat!(env!("CARGO_MANIFEST_DIR"), "/...")`. A path split
            // into literal fragments stays unsupported on purpose: in a
            // mirrored tree those are source guards behind test-only
            // features, and staging what they name rebuilds a crate
            // whenever another crate's tests change.
            let _: kw::concat = input.parse()?;
            let _: Token![!] = input.parse()?;
            let concat;
            syn::parenthesized!(concat in input);
            let _: kw::env = concat.parse()?;
            let _: Token![!] = concat.parse()?;
            let env;
            syn::parenthesized!(env in concat);
            let env_var: syn::LitStr = env.parse()?;
            if env_var.value() != "CARGO_MANIFEST_DIR" {
                return Err(syn::Error::new(
                    env_var.span(),
                    "unsupported environment variable",
                ));
            }
            let _: Option<Token![,]> = env.parse()?;
            let _: Token![,] = concat.parse()?;
            let relative_path: syn::LitStr = concat.parse()?;
            if !relative_path.value().starts_with('/') {
                return Err(syn::Error::new(
                    relative_path.span(),
                    "expected path to start with path separator",
                ));
            }
            let _: Option<Token![,]> = concat.parse()?;
            let _: Option<Token![,]> = input.parse()?;
            Ok(IncludePath::RelativeToManifestDir(relative_path.value()))
        } else {
            Err(input.error("unsupported include path expression"))
        }
    }
}

fn parse_cfg_select(input: syn::parse::ParseStream) -> Result<Vec<syn::Stmt>, syn::Error> {
    let mut statements = Vec::new();
    while !input.is_empty() {
        if input.peek(Token![_]) {
            let _: Token![_] = input.parse()?;
        } else if input.peek(syn::LitBool) {
            let _: syn::LitBool = input.parse()?;
        } else {
            let _: syn::Meta = input.parse()?;
        }
        let _: Token![=>] = input.parse()?;
        if input.peek(syn::token::Brace) {
            let block;
            syn::braced!(block in input);
            statements.extend(syn::Block::parse_within(&block)?);
        } else {
            let expr: syn::Expr = input.parse()?;
            statements.push(syn::Stmt::Expr(expr, None));
            if !input.is_empty() {
                let _: Token![,] = input.parse()?;
            }
        }
    }
    Ok(statements)
}

#[derive(Debug)]
enum CfgExpr {
    Block(syn::Block),
    If(CfgIf),
}

#[derive(Debug)]
struct CfgIf {
    then_branch: syn::Block,
    else_branch: Option<Box<CfgExpr>>,
}

impl syn::parse::Parse for CfgIf {
    fn parse(input: syn::parse::ParseStream) -> Result<Self, syn::Error> {
        let _: Token![if] = input.parse()?;

        // Exactly one attribute.
        let _: Token![#] = input.parse()?;
        let meta;
        syn::bracketed!(meta in input);
        let _: syn::Meta = meta.parse()?;

        Ok(CfgIf {
            then_branch: input.parse()?,
            else_branch: {
                if input.parse::<Option<Token![else]>>()?.is_some() {
                    Some(Box::new(
                        input
                            .parse::<syn::Block>()
                            .map(CfgExpr::Block)
                            .or_else(|_| input.parse::<CfgIf>().map(CfgExpr::If))?,
                    ))
                } else {
                    None
                }
            },
        })
    }
}

fn ignore_nested_meta(input: syn::parse::ParseStream) -> syn::Result<()> {
    if input.parse::<Option<Token![=]>>()?.is_some() {
        let _: syn::Lit = input.parse()?;
    } else if input.peek(syn::token::Paren) {
        let content;
        syn::parenthesized!(content in input);
        let _: TokenStream = content.parse()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::Path;

    use super::Error;
    use super::crate_srcfiles;

    macro_rules! cargo_manifest_dir {
        ($(
            $path:expr => { $($content:tt)* }
        )+) => {{
            let dir = tempfile::tempdir().unwrap();
            $(
                let file = dir.path().join($path);
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(file, stringify!($($content)*)).unwrap();
            )+
            dir
        }};
    }

    #[track_caller]
    fn assert_srcfiles(manifest_dir: &Path, expected: &[&str]) {
        let crate_root = manifest_dir.join("src").join("lib.rs");
        let res = crate_srcfiles(manifest_dir, &crate_root);

        assert_eq!(
            res.files
                .iter()
                .map(|path| path.strip_prefix(manifest_dir).unwrap())
                .collect::<BTreeSet<_>>(),
            expected.iter().map(Path::new).collect::<BTreeSet<_>>(),
        );

        if !res.errors.is_empty() {
            panic!(
                "crate_srcfiles errors: {:#?}",
                res.errors.iter().map(Error::to_string).collect::<Vec<_>>(),
            );
        }
    }

    #[test]
    fn test_mod() {
        let dir = cargo_manifest_dir! {
            // Naming:
            // p = module declaration has path attribute ("Path")
            // c = no path attribute ("Conventional" location)
            // d = module located in subdirectory with mod.rs ("Directory")
            // n = no subdirectory ("Neighbor")
            // i = in-line module with braced contents in the same file ("Inline")
            // ABCD = depth
            "src/lib.rs" => {
                mod A_cn;
                mod A_cd;
                mod A_ci {
                    mod B_cn;
                    mod B_cd;
                    mod B_ci {
                        mod C_cn;
                    }

                    #[path = "bp.rs"]
                    mod B_p;

                    const _: &str = include_str!("str3.txt");
                }

                #[path = "api"]
                mod A_pi {
                    #[path = "bp.rs"]
                    mod B_p;
                }

                const _: &str = include_str!("../str1.txt");
                const _: &str = include_str!("str2.txt");
                const _: &[u8] = include_bytes!("subdir/bytes1.txt");

                include!(concat!(env!("OUT_DIR"), "/generated.rs"));
            }

            "src/A_cn.rs" => {
                mod B_cn;
                mod B_cd;
                mod B_ci {
                    mod r#C_cn;
                    mod r#C_cd;
                    mod r#C_ci {
                        mod D_cn;
                    }
                }

                #[path = "bpi"]
                mod B_pi {
                    mod C_cn;
                }

                const _: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/str4.txt"));
            }

            "src/api/bp.rs" => {
                // Because bp.rs was loaded via `path`, it's considered a
                // "mod-rs" file. So dp.rs is loaded relative to `src/api/C_ci/`.
                // If this had not been a "mod-rs" file, dp.rs would be loaded
                // from `src/api/bp/C_ci/`.
                mod C_ci {
                    #[path = "dp.rs"]
                    mod D_p;
                }

                #[path = "../cp.rs"]
                mod C_p;

                include!("include/include.rs");
            }

            "src/A_ci/bp.rs" => {
                mod C_ci {
                    #[path = "dp.rs"]
                    mod D_p;
                }
            }

            "src/api/include/include.rs" => {
                mod C_cn;
            }

            "src/A_cn/B_cn.rs" => {}
            "src/A_cn/B_cd/mod.rs" => {}
            "src/A_cn/B_ci/C_cn.rs" => {}
            "src/A_cn/B_ci/C_cd/mod.rs" => {}
            "src/A_cn/B_ci/C_ci/D_cn.rs" => {}
            "src/A_cd/mod.rs" => {}
            "src/A_ci/B_cn.rs" => {}
            "src/A_ci/B_cd/mod.rs" => {}
            "src/A_ci/B_ci/C_cn.rs" => {}
            "src/A_ci/C_ci/dp.rs" => {}
            "src/api/C_ci/dp.rs" => {}
            "src/api/include/C_cn.rs" => {}
            "src/bpi/C_cn.rs" => {}
            "src/cp.rs" => {}
            "str1.txt" => {}
            "src/str2.txt" => {}
            "src/str3.txt" => {}
            "src/str4.txt" => {}
            "src/subdir/bytes1.txt" => {}
        };

        assert_srcfiles(
            dir.path(),
            &[
                "src/lib.rs",
                "src/A_cn.rs",
                "src/A_cn/B_cn.rs",
                "src/A_cn/B_cd/mod.rs",
                "src/A_cn/B_ci/C_cn.rs",
                "src/A_cn/B_ci/C_cd/mod.rs",
                "src/A_cn/B_ci/C_ci/D_cn.rs",
                "src/A_cd/mod.rs",
                "src/A_ci/B_cn.rs",
                "src/A_ci/B_cd/mod.rs",
                "src/A_ci/B_ci/C_cn.rs",
                "src/A_ci/C_ci/dp.rs",
                "src/A_ci/bp.rs",
                "src/api/bp.rs",
                "src/api/C_ci/dp.rs",
                "src/api/include/C_cn.rs",
                "src/api/include/include.rs",
                "src/bpi/C_cn.rs",
                "src/cp.rs",
                "src/str2.txt",
                "src/str3.txt",
                "src/str4.txt",
                "src/subdir/bytes1.txt",
                "str1.txt",
            ],
        );
    }

    #[test]
    fn test_cfg_if() {
        let dir = cargo_manifest_dir! {
            "src/lib.rs" => {
                cfg_if::cfg_if! {
                    if #[cfg(target_os = "linux")] {
                        mod linux;
                    } else if #[cfg(windows)] {
                        mod windows;
                    } else {
                        mod unknown;
                    }
                }
            }
            "src/linux.rs" => {}
            "src/windows.rs" => {}
            "src/unknown.rs" => {}
        };

        assert_srcfiles(
            dir.path(),
            &[
                "src/lib.rs",
                "src/linux.rs",
                "src/windows.rs",
                "src/unknown.rs",
            ],
        );
    }

    #[test]
    fn test_cfg_select() {
        let dir = cargo_manifest_dir! {
            "src/lib.rs" => {
                cfg_select! {
                    target_os = "linux" => {
                        mod linux;
                    }
                    windows => {
                        mod windows;
                    }
                    _ => {
                        mod unknown;
                    }
                }
            }
            "src/linux.rs" => {}
            "src/windows.rs" => {}
            "src/unknown.rs" => {}
        };

        assert_srcfiles(
            dir.path(),
            &[
                "src/lib.rs",
                "src/linux.rs",
                "src/windows.rs",
                "src/unknown.rs",
            ],
        );
    }

    #[test]
    fn test_doc_include() {
        let dir = cargo_manifest_dir! {
            "src/lib.rs" => {
                #[doc = include_str!("../README.md")]
                const _: () = ();
            }
            "README.md" => {}
        };

        assert_srcfiles(dir.path(), &["src/lib.rs", "README.md"]);
    }

    #[test]
    fn test_debugger_visualizer() {
        let dir = cargo_manifest_dir! {
            "src/lib.rs" => {
                #[cfg(windows)]
                mod windows;
                #[cfg(unix)]
                #[debugger_visualizer(gdb_script_file = "unix.py")]
                mod unix;
            }
            "src/windows.rs" => {
                #![debugger_visualizer(natvis_file = "windows.natvis")]
            }
            "src/unix.rs" => {}
            "src/windows.natvis" => {}
            "src/unix.py" => {}
            "src/unused.natvis" => {}
            "src/unused.py" => {}
        };

        assert_srcfiles(
            dir.path(),
            &[
                "src/lib.rs",
                "src/unix.py",
                "src/unix.rs",
                "src/windows.natvis",
                "src/windows.rs",
            ],
        );
    }
    #[test]
    fn test_include_nested_in_macro() {
        let dir = cargo_manifest_dir! {
            "src/lib.rs" => {
                pub fn f() {
                    let _ = vec![include_str!("a.txt"), include_str!("b.txt")];
                    assert_eq!(include_bytes!("c.bin"), b"");
                    custom_macro! { x = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/d.txt")) }
                    let _ = include_str!(concat!(env!("OUT_DIR"), "/generated.txt"));
                }
            }
            "src/a.txt" => {}
            "src/b.txt" => {}
            "src/c.bin" => {}
            "src/d.txt" => {}
        };

        assert_srcfiles(
            dir.path(),
            &[
                "src/a.txt",
                "src/b.txt",
                "src/c.bin",
                "src/d.txt",
                "src/lib.rs",
            ],
        );
    }

    #[test]
    fn test_nested_include_keeps_errors_that_miss_sources() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        fs::create_dir_all(&src).unwrap();
        // The included file reaches a module syn cannot parse, and that
        // module declares another one. Nothing reaches b.rs, so the scan
        // has to stay incomplete rather than quiet like a missing fixture.
        fs::write(src.join("lib.rs"), "my_macro! { include!(\"gen.rs\") }\n").unwrap();
        fs::write(src.join("gen.rs"), "mod a;\n").unwrap();
        fs::write(src.join("a.rs"), "mod b; fn broken( {\n").unwrap();
        fs::write(src.join("b.rs"), "").unwrap();

        let res = crate_srcfiles(dir.path(), &src.join("lib.rs"));

        assert!(
            res.errors.iter().any(|err| err.misses_sources()),
            "a parser error under a nested include must mark the scan incomplete: {:?}",
            res.errors,
        );
        assert!(res.files.contains(&src.join("gen.rs")));
        assert!(res.files.contains(&src.join("a.rs")));

        // A missing file in the same position stays quiet.
        fs::write(
            src.join("lib.rs"),
            "my_macro! { include!(\"missing.rs\") }\n",
        )
        .unwrap();
        let res = crate_srcfiles(dir.path(), &src.join("lib.rs"));
        assert!(res.errors.is_empty(), "{:?}", res.errors);
    }
}
