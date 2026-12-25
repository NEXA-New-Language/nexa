//! Module loading: `import` resolution.
//!
//! `import "utils.nexa"` loads a file relative to the directory of the
//! file containing the import; `import mylib` loads a package declared in
//! ilico.toml `[dependencies]`, resolved to that package's entry file by the
//! project system. The loader runs before semantic analysis: it splices
//! each imported file's statements in place of the `import` statement, so
//! the rest of the compiler sees one flat program with one namespace —
//! like C's `#include`, but with cycle detection and diamond
//! de-duplication (a file already loaded is imported again as a no-op).
//!
//! The imported file's top-level statements run at the import point, in
//! program order, before the importing file's later statements. Its actions
//! and declarations become available to the whole program.

use crate::diagnostics::Diagnostic;
use crate::span::Span;
use crate::syntax::ast::{ImportTarget, Program, Stmt};
use crate::syntax::lexer::Lexer;
use crate::syntax::parser::Parser;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Where package imports resolve to: package name -> entry file, from
/// ilico.toml `[dependencies]` (see `DependencyManager::resolve_all`).
/// An empty context means file imports only; a package import then errors
/// with a hint to declare the package.
#[derive(Debug, Default)]
pub struct ImportContext {
    pub packages: HashMap<String, PathBuf>,
}

impl ImportContext {
    pub fn empty() -> Self {
        Self::default()
    }
}

/// Load a program from its entry file, resolving every `import`
/// recursively. The returned program has no top-level `Import` statements
/// left, and its `sources` name the file each statement came from.
pub fn load_program(entry: &Path, ctx: &ImportContext) -> Result<Program, Diagnostic> {
    let mut loader = Loader {
        ctx,
        loading: Vec::new(),
        loaded: HashSet::new(),
    };
    loader.load_file(entry)
}

struct Loader<'a> {
    ctx: &'a ImportContext,
    /// Files currently being loaded (the import chain): a target already on
    /// this stack is a circular import.
    loading: Vec<PathBuf>,
    /// Files already fully loaded: importing one again is a no-op, which is
    /// what makes diamond imports (two files importing the same file) work.
    loaded: HashSet<PathBuf>,
}

impl<'a> Loader<'a> {
    fn load_file(&mut self, path: &Path) -> Result<Program, Diagnostic> {
        let display = path.display().to_string();
        let source = fs::read_to_string(path).map_err(|e| {
            Diagnostic::error(
                "IO Error",
                display.clone(),
                Span::new(0, 0, 1, 1),
                format!("Cannot read source file '{}': {}", display, e),
                None,
            )
        })?;
        let canonical = fs::canonicalize(path).map_err(|e| {
            Diagnostic::error(
                "IO Error",
                display.clone(),
                Span::new(0, 0, 1, 1),
                format!("Cannot resolve source file '{}': {}", display, e),
                None,
            )
        })?;
        if self.loaded.contains(&canonical) {
            return Ok(empty_program());
        }
        self.loading.push(canonical.clone());

        let mut lexer = Lexer::new(&display, &source);
        let tokens = lexer.tokenize()?;
        let mut parser = Parser::new(&display, tokens);
        let program = parser.parse_program()?;

        let mut statements = Vec::new();
        let mut sources = Vec::new();
        let importing_dir = path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        for (stmt, source_file) in program.statements.into_iter().zip(program.sources) {
            if let Stmt::Import { target, span } = &stmt {
                let imported = self.load_import(target, *span, &display, &importing_dir)?;
                statements.extend(imported.statements);
                sources.extend(imported.sources);
            } else {
                statements.push(stmt);
                sources.push(source_file);
            }
        }

        self.loading.pop();
        self.loaded.insert(canonical);
        Ok(Program {
            statements,
            sources,
            span: program.span,
        })
    }

    /// Resolve one import directive to a loaded program (empty when the
    /// file was already loaded by an earlier import).
    fn load_import(
        &mut self,
        target: &ImportTarget,
        span: Span,
        importing_file: &str,
        importing_dir: &Path,
    ) -> Result<Program, Diagnostic> {
        let (path, label) = match target {
            ImportTarget::File(rel) => {
                if !rel.ends_with(".nexa") {
                    return Err(Diagnostic::error(
                        "Import Error",
                        importing_file,
                        span,
                        format!("Import path '{}' must end in '.nexa'.", rel),
                        Some("Write import \"utils.nexa\".".into()),
                    ));
                }
                (importing_dir.join(rel), format!("'{}'", rel))
            }
            ImportTarget::Package(name) => match self.ctx.packages.get(name) {
                Some(entry) => (entry.clone(), format!("package '{}'", name)),
                None => {
                    return Err(Diagnostic::error(
                        "Import Error",
                        importing_file,
                        span,
                        format!(
                            "Package '{}' is not declared in ilico.toml [dependencies].",
                            name
                        ),
                        Some(format!(
                            "Add it with: ilico add {} (index), ilico add --git <url>, or ilico add {} --path <directory>",
                            name, name
                        )),
                    ));
                }
            },
        };
        let canonical = fs::canonicalize(&path).map_err(|_| {
            Diagnostic::error(
                "Import Error",
                importing_file,
                span,
                format!("Cannot find imported {} at '{}'.", label, path.display()),
                Some("Check the path relative to the importing file.".into()),
            )
        })?;
        if self.loading.contains(&canonical) {
            let chain: Vec<String> = self
                .loading
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            return Err(Diagnostic::error(
                "Import Error",
                importing_file,
                span,
                format!(
                    "Circular import involving {} (chain: {}).",
                    label,
                    chain.join(" -> ")
                ),
                Some("Break the cycle by moving the shared code into a third file.".into()),
            ));
        }
        if self.loaded.contains(&canonical) {
            return Ok(empty_program());
        }
        self.load_file(&path)
    }
}

fn empty_program() -> Program {
    Program {
        statements: Vec::new(),
        sources: Vec::new(),
        span: Span::new(0, 0, 1, 1),
    }
}
