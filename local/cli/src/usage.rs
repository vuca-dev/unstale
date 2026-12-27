//! Lexical matching over the repository: no model, no index. Ported from the Slice 0 harness (`fw_spike._lits`, `_hit`;
//! the whole-token applied check from `replay.py`).

use aho_corasick::{AhoCorasick, MatchKind};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::cell::RefCell;
use std::sync::Mutex;

use crate::stack::walker;
use crate::util::{cargo_import_name, normalize_purl, purl_name};

const TEXT_EXT: &[&str] = &[
    "js", "jsx", "ts", "tsx", "mjs", "cjs", "mts", "cts", "json", "jsonc", "json5", "prisma", "graphql", "gql", "yml", "yaml", "toml",
    "vue", "svelte", "astro", "css", "scss", "html", "sql", "py", "pyi", "rs",
];
/// Source-code extensions of each ecosystem the client reads (package URL type). Config and data files are shared
/// by every ecosystem; code of another ecosystem's language never evidences a technology (Next.js `connection` in a
/// `.py` file, a Pulumi term in a Python sandbox).
const CODE_EXT: &[(&str, &[&str])] = &[
    ("npm", &["js", "jsx", "ts", "tsx", "mjs", "cjs", "mts", "cts", "vue", "svelte", "astro"]),
    ("pypi", &["py", "pyi"]),
    ("cargo", &["rs"]),
];

/// Whether `path` is source code of an ecosystem other than `ecosystem` (a package URL type).
pub fn foreign_code(path: &str, ecosystem: &str) -> bool {
    let ext = path.rsplit_once('.').map(|(_, x)| x.to_ascii_lowercase()).unwrap_or_default();
    CODE_EXT.iter().any(|(e, exts)| *e != ecosystem && exts.contains(&ext.as_str()))
        && !CODE_EXT.iter().any(|(e, exts)| *e == ecosystem && exts.contains(&ext.as_str()))
}

/// Whether `path` is source code of `ecosystem`'s own languages.
pub fn own_code(path: &str, ecosystem: &str) -> bool {
    let ext = path.rsplit_once('.').map(|(_, x)| x.to_ascii_lowercase()).unwrap_or_default();
    CODE_EXT.iter().any(|(e, exts)| *e == ecosystem && exts.contains(&ext.as_str()))
}

/// A literal that is one plain word (`cache`, `plugins`, `Comment`, `.extend`): every codebase writes it for its own
/// reasons, so on its own it is no sign of a technology. Identifiers of more than one word (`setTimeout`,
/// `minimumCacheTTL`), paths, qualified names (`z.object`) and file names are not plain words.
pub fn plain_word(lit: &str) -> bool {
    let s = lit.strip_prefix('.').unwrap_or(lit);
    let mut cs = s.chars();
    cs.next().is_some_and(|c| c.is_ascii_alphabetic()) && cs.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
}

/// A literal that is one identifier of more than one word (`defaultOptions`, `toBeCalledWith`, `.safeParse`): any code
/// can declare one of its own (a local `const defaultOptions`), so in a file that neither imports the technology nor is
/// named by its records it is no sign of the technology's API. Plain words, qualified names, hyphenated tokens
/// (`overflow-ellipsis`), paths and file names are not.
pub fn identifier(lit: &str) -> bool {
    let s = lit.strip_prefix('.').unwrap_or(lit);
    !plain_word(lit) && s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_' || c == '$') && is_word(s)
}

/// A literal that is a command-line flag (`--scope`, `--detect-async-leaks`, `--import tsx`): two dashes, then a letter.
/// Every CLI has flags of these names, so one counts only on a command line that runs the technology
/// (`command_words`, `Hits::flag_lines`). Single-dash literals are CSS (`-webkit-…`) or too short to be matched.
pub fn cli_flag(lit: &str) -> bool {
    lit.strip_prefix("--").is_some_and(|r| r.starts_with(|c: char| c.is_ascii_alphabetic()))
}

/// The words that run a package from a command line: its name, a scoped package's scope (`@playwright/test` runs as
/// `playwright`; its name only when one starts with the other, `@biomejs/biome`, since `test` or `cli` is any script's
/// word), and the name's first hyphen-separated word (`webpack-cli` as `webpack`, an `eslint-plugin-*` on an `eslint`
/// line). Lowercase.
pub fn command_words(purl: &str) -> Vec<String> {
    let Some(name) = purl_name(purl) else { return vec![] };
    let name = name.to_ascii_lowercase();
    let words: Vec<String> = match name.strip_prefix('@').and_then(|s| s.split_once('/')) {
        Some((scope, base)) if scope.starts_with(base) || base.starts_with(scope) => vec![scope.to_string(), base.to_string()],
        Some((scope, _)) => vec![scope.to_string()],
        None => vec![name.clone(), name.split('-').next().unwrap_or("").to_string()],
    };
    let mut out: Vec<String> = vec![];
    for w in words {
        if w.len() >= 2 && !out.contains(&w) {
            out.push(w);
        }
    }
    out
}

/// Words on the command line holding byte `at` of `text`: its line, joined with the lines a trailing `\` continues
/// from or into. Split at anything but `[A-Za-z0-9_-]` (`npx turbo`, `node_modules/.bin/turbo`), lowercase.
fn line_words(text: &str, at: usize) -> impl Iterator<Item = String> + '_ {
    let b = text.as_bytes();
    let continued = |end: usize| text[..end].trim_end_matches(['\r', ' ', '\t']).ends_with('\\');
    let mut start = text[..at].rfind('\n').map_or(0, |i| i + 1);
    while start > 0 && continued(start - 1) {
        start = text[..start - 1].rfind('\n').map_or(0, |i| i + 1);
    }
    let mut end = text[at..].find('\n').map_or(b.len(), |i| at + i);
    while end < b.len() && continued(end) {
        end = text[end + 1..].find('\n').map_or(b.len(), |i| end + 1 + i);
    }
    text[start..end].split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-')).filter(|w| !w.is_empty()).map(str::to_ascii_lowercase)
}

/// Whether `text` writes the identifier `lit` on a command line that runs the technology: a line (with its `\\`
/// continuations) holding one of `words` (`command_words`), as a script passing its value runs it (`eslint ./packages
/// --flag v10_config_lookup_from_file` in `package.json`). A file that neither imports the technology nor is named by
/// its records still uses it there.
pub fn on_command_line(text: &str, lit: &str, words: &[String]) -> bool {
    let flag = cli_flag(lit);
    let ident = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$' || (flag && c == '-'));
    text.match_indices(lit)
        .any(|(i, _)| !ident(text[..i].chars().next_back()) && !ident(text[i + lit.len()..].chars().next()) && line_words(text, i).any(|w| words.contains(&w)))
}

/// Stylesheets, where `--name` is a custom property (`--spacing`), never a flag.
const STYLE_EXT: &[&str] = &["css", "scss", "sass", "less"];

/// The literals whose hits are the files that name a package, by the ecosystem's own syntax: a quoted npm specifier or
/// subpath (`'vitest'`, `"next/image"`; manifests, CSS `@import`) and the same at a module position in code
/// (`module_naming`), a Python `import`/`from` or a quoted requirement (`"pydantic>=2"` in `pyproject.toml`). Matched in
/// `find`'s one pass.
pub fn naming_lits(purl: &str) -> Vec<String> {
    let Some(name) = purl_name(purl) else { return vec![] };
    if normalize_purl(purl).starts_with("pkg:cargo/") {
        return cargo_naming_lits(purl, &[]);
    }
    if normalize_purl(purl).starts_with("pkg:pypi/") {
        // A module boundary after the name, so `requests` is not named by `import requests_cache`.
        let module = name.to_ascii_lowercase().replace('-', "_");
        let mut out = vec![];
        for end in [" ", ".", ",", "\n", "\r", ";"] {
            out.push(format!("import {module}{end}"));
            out.push(format!("from {module}{end}"));
        }
        for q in ["'", "\""] {
            for end in [q, ">", "<", "=", "~", "!", "[", " ", ";"] {
                out.push(format!("{q}{name}{end}"));
            }
        }
        return out;
    }
    let quoted: Vec<String> = ["'", "\""].iter().flat_map(|q| [format!("{q}{name}{q}"), format!("{q}{name}/")]).collect();
    let module = NPM_MODULE_AT.iter().flat_map(|at| quoted.iter().map(move |q| format!("{at}{q}")));
    quoted.iter().cloned().chain(module).collect()
}

/// A Cargo package's dependency-local aliases, each with the manifest directories that declare it.
pub type CargoAliases = BTreeMap<String, BTreeSet<String>>;

/// Rust path spellings for a Cargo package and any dependency-local aliases. This only changes Rust identifiers,
/// never the Cargo PURL or package name.
pub fn cargo_naming_lits(purl: &str, aliases: &[String]) -> Vec<String> {
    if !normalize_purl(purl).starts_with("pkg:cargo/") { return vec![]; }
    let mut names = vec![];
    if let Some(name) = purl_name(purl) { names.push(cargo_import_name(&name)); }
    names.extend(aliases.iter().map(|a| cargo_import_name(a)));
    names.sort(); names.dedup();
    names.into_iter().flat_map(|name| [
        format!("{name}::"),
        format!("use {name}::"),
        format!("use {name};"),
        format!("use {name} as "),
        format!("extern crate {name};"),
        format!("extern crate {name} as "),
    ]).collect()
}

/// What precedes a quoted specifier where JavaScript code loads it as a module: `import … from`, a side-effect or
/// dynamic `import`, `require` and `require.resolve`, a test runner's module mock or original (`vi.mock`,
/// `jest.doMock`, `jest.requireActual`, `vi.importActual`), and a triple-slash `types` reference. Loader calls only:
/// `path.resolve('sharp')` or a local `mock('sharp')` is a string.
const NPM_MODULE_AT: &[&str] = &[
    "from ",
    "import ",
    "import(",
    "require(",
    "require.resolve(",
    "vi.mock(",
    "jest.mock(",
    "vi.doMock(",
    "jest.doMock(",
    "requireActual(",
    "importActual(",
    "requireMock(",
    "importMock(",
    "types=",
];

/// Whether a naming literal (`naming_lits`) names the package at a module position, which is what makes code about
/// it. A quoted name alone does not: `type Falloff = 'linear' | 'sharp'` is a string, not an import of sharp. In data
/// and config files (manifests, `tsconfig.json` types, CSS `@import`) any quoted form names it.
pub fn module_naming(lit: &str) -> bool {
    lit.starts_with("import ") || lit.starts_with("from ") || rust_use_literal(lit) || NPM_MODULE_AT.iter().any(|at| lit.starts_with(at))
}

/// A Rust `use`/`extern crate` form of `cargo_naming_lits` (`use serde_json::`, `use x;`, `use x as `, `extern crate
/// x;`), not any literal that begins with `use `: a JavaScript directive such as `'use cache'` is not an import.
fn rust_use_literal(lit: &str) -> bool {
    (lit.starts_with("use ") && (lit.ends_with("::") || lit.ends_with(';') || lit.ends_with(" as ")))
        || (lit.starts_with("extern crate ") && (lit.ends_with(';') || lit.ends_with(" as ")))
}

/// A literal that is a relative path (`./src/*`, `../`): in a dependency's record it is a subpath of the dependency's
/// own package or a path of the repository, never the repository's own package layout.
pub fn relative_path(lit: &str) -> bool {
    lit.starts_with("./") || lit.starts_with("../")
}

/// The fields of an npm manifest that lay out the repository's own package: its entry points, export and import maps,
/// published files, binaries and workspaces. A relative path in them is this package's, so a dependency's literal
/// (`./src/*` from a record about vitest's exports) never matches there.
const OWN_LAYOUT_FIELDS: &[&str] = &[
    "main", "module", "browser", "react-native", "types", "typings", "exports", "imports", "files", "bin", "man", "directories",
    "workspaces", "typesVersions", "sideEffects", "unpkg", "jsdelivr", "source", "style",
];

/// A `package.json`'s text without its own-layout fields (`OWN_LAYOUT_FIELDS`); `None` when it is not a JSON object.
fn without_own_layout(text: &str) -> Option<String> {
    let mut v: serde_json::Value = serde_json::from_str(text).ok()?;
    let o = v.as_object_mut()?;
    for f in OWN_LAYOUT_FIELDS {
        o.remove(*f);
    }
    Some(v.to_string())
}

/// The package subpath a relative literal names (`./src/*` → `src/`, `./config` → `config`): a trailing `*` dropped,
/// at least one character left, no quote or whitespace. Whether the record means the package's subpath is the
/// caller's question (`funnel::tech_lits`).
pub fn subpath(lit: &str) -> Option<&str> {
    let x = lit.strip_prefix("./")?;
    let x = x.strip_suffix('*').unwrap_or(x);
    (!x.is_empty() && !x.starts_with(['/', '.', '*']) && !x.contains(|c: char| c.is_whitespace() || c == '\'' || c == '"' || c == '`' || c == '*'))
        .then_some(x)
}

/// The literals whose hits are the files that name subpath `x` of a package (`subpath`): `<package>/x` as a quoted
/// specifier, ending at the quote or a further `/` (`'vitest/src/`, `"knip/config"`), and the same at a module position
/// (`module_naming`). npm only; empty for other ecosystems.
pub fn subpath_lits(purl: &str, x: &str) -> Vec<String> {
    let Some(name) = purl_name(purl) else { return vec![] };
    if !normalize_purl(purl).starts_with("pkg:npm/") {
        return vec![];
    }
    let quoted: Vec<String> = ["'", "\""]
        .iter()
        .flat_map(|q| if x.ends_with('/') { vec![format!("{q}{name}/{x}")] } else { vec![format!("{q}{name}/{x}{q}"), format!("{q}{name}/{x}/")] })
        .collect();
    let module = NPM_MODULE_AT.iter().flat_map(|at| quoted.iter().map(move |q| format!("{at}{q}")));
    quoted.iter().cloned().chain(module).collect()
}

/// Which files can evidence one technology, and which of those are about it.
///
/// A file can use a technology when it is source code of the technology's ecosystem in a package that declares it
/// (any enclosing one: a workspace package may rely on the root's dependencies), or when it names the technology: its
/// text names one of its packages as a module (`naming_lits`; a manifest listing it), its path names a package
/// (`vitest.config.ts`, `.eslintrc.json`, `prisma/schema.prisma`, `*.prisma`), or the technology's records name it as a
/// file (`tsconfig.json`): a config file it reads. Data, config and markup files that do none of this (dashboard JSON,
/// translations, Go linter YAML, Kubernetes manifests) never evidence it, nor does another ecosystem's code.
///
/// A file is about the technology when it is code that imports it (a quoted specifier at a module position,
/// `module_naming`: a string such as `'sharp'` in a union type is not an import) or its path names it. Evidence lists
/// only files that hold the literal itself, by these rules, and files about the technology come first: they are where
/// its calls are.
/// - A plain word (`plain_word`) is shown only from files about the technology.
/// - An identifier (`identifier`) is shown only from those, or from a file the technology's records name.
/// - A qualified literal matched only by its tail is shown under the tail's rule when the tail is an identifier
///   (`expect.toBeCalledWith` written `expect(x).toBeCalledWith`), and never when it is a plain word: `node.properties`
///   is not `z.properties`.
///
/// The queue's order still counts every hit in a file that can use the technology (`Evidence::used`).
pub struct Scope<'a> {
    ecosystem: &'a str,
    owners: &'a [&'a str],
    /// Packages that declare the technology or depend on a workspace package that does (`with_reach`; else `owners`):
    /// where a file its records name (`middleware.ts`, `eslint.config.mjs`) is its file.
    reach: &'a [&'a str],
    /// Lowercase package names and npm scopes, for path names.
    stems: Vec<String>,
    /// Lowercase package names (and a Python name's import spelling, `-` as `_`), for `own_source`.
    names: Vec<String>,
    naming: HashSet<&'a str>,
    /// Of `naming`, the files that name a package at a module position (`module_naming`).
    importing: HashSet<&'a str>,
    config_names: BTreeSet<String>,
    hits: &'a Hits,
    /// `Repo::paths`, which `Hits::ix` indexes.
    paths: &'a [String],
    /// Per path index: whether the file names the technology's packages, and whether at a module position; and its
    /// `file`, once (0 not yet; else 1 + `None`/`Some(false)`/`Some(true)`): the same files come up for every literal.
    named_at: Vec<(bool, bool)>,
    /// Some of the repository's own code imports one of the technology's packages: it is a library code reaches by
    /// importing it, so its API in code that does not import it is another module's (`classify`).
    imported: bool,
    /// The files' texts (`with_repo`), for `platform_global`.
    repo: Option<&'a Repo>,
    memo: RefCell<Vec<u8>>,
}

impl<'a> Scope<'a> {
    /// `purls`: the technology's components; `lits`: its literals (the file-name ones mark config files it reads).
    pub fn new<'l>(
        ecosystem: &'a str,
        owners: &'a [&'a str],
        purls: impl IntoIterator<Item = &'l String>,
        lits: impl IntoIterator<Item = &'l String>,
        hits: &'a Hits,
        paths: &'a [String],
    ) -> Self {
        let mut stems = vec![];
        let mut names: Vec<String> = vec![];
        let mut naming = HashSet::new();
        let mut importing = HashSet::new();
        let mut named_at = vec![(false, false); paths.len()];
        for p in purls {
            for l in naming_lits(p) {
                let module = module_naming(&l);
                let files = hits.usage.get(&l).into_iter().flatten().map(String::as_str);
                if module {
                    let files: Vec<&str> = files.collect();
                    naming.extend(files.iter().copied());
                    importing.extend(files);
                } else {
                    naming.extend(files);
                }
                for x in hits.ix.get(&l).into_iter().flatten() {
                    if let Some(n) = named_at.get_mut(*x as usize) {
                        n.0 = true;
                        n.1 |= module;
                    }
                }
            }
            let name = purl_name(p).unwrap_or_default().to_ascii_lowercase();
            for n in [name.clone(), name.replace(['-', '.'], "_")] {
                if !n.is_empty() && !names.contains(&n) {
                    names.push(n);
                }
            }
            // `@playwright/test` names `playwright`, not every `test/` directory; `vitest` names `vitest`.
            let stem = name.strip_prefix('@').map_or(name.as_str(), |scoped| scoped.split('/').next().unwrap_or(""));
            if stem.len() >= 3 && !stems.iter().any(|s| s == stem) {
                stems.push(stem.to_string());
            }
        }
        let config_names = lits
            .into_iter()
            .filter(|l| l.contains('.') && !l.contains(char::is_whitespace) && !l.contains('/'))
            .map(|l| l.to_ascii_lowercase())
            .collect();
        let memo = RefCell::new(vec![0; paths.len()]);
        let imported = importing.iter().any(|p| own_code(p, ecosystem));
        Scope { ecosystem, owners, reach: owners, stems, names, naming, importing, config_names, hits, paths, named_at, imported, repo: None, memo }
    }

    /// The repository whose texts `platform_global` reads.
    pub fn with_repo(mut self, repo: &'a Repo) -> Self {
        self.repo = Some(repo);
        self
    }

    /// Add package-specific Cargo aliases to module naming and import ownership. Aliases affect `.rs` source matching
    /// only; the component identities remain their original Cargo PURLs.
    /// The crate's Rust path spellings name it in any file; an alias's only under the manifest directories declaring
    /// it, as a Cargo alias is local to its package.
    pub fn with_cargo_aliases<'b>(mut self, purls: impl IntoIterator<Item = &'b String>, aliases: &BTreeMap<String, CargoAliases>) -> Self {
        // An alias is a Rust identifier: it names the crate in that package's Rust source only.
        let under = |path: &str, dirs: Option<&BTreeSet<String>>| {
            dirs.is_none_or(|dirs| {
                path.ends_with(".rs") && dirs.iter().any(|d| d == "." || path.strip_prefix(d.as_str()).is_some_and(|r| r.starts_with('/')))
            })
        };
        for purl in purls.into_iter().filter(|p| normalize_purl(p).starts_with("pkg:cargo/")) {
            let own = cargo_naming_lits(purl, &[]);
            let declared = aliases.get(&normalize_purl(purl));
            let alias_lits = declared.into_iter().flatten().flat_map(|(alias, dirs)| {
                cargo_naming_lits(purl, std::slice::from_ref(alias)).into_iter().filter(|l| !own.contains(l)).map(move |l| (l, Some(dirs)))
            });
            let lits: Vec<(String, Option<&BTreeSet<String>>)> = own.iter().cloned().map(|l| (l, None)).chain(alias_lits).collect();
            for (lit, dirs) in lits {
                let files: Vec<&str> = self.hits.usage.get(&lit).into_iter().flatten().map(String::as_str).filter(|p| under(p, dirs)).collect();
                self.naming.extend(files.iter().copied());
                self.importing.extend(files);
                for x in self.hits.ix.get(&lit).into_iter().flatten() {
                    if !self.paths.get(*x as usize).is_some_and(|p| under(p, dirs)) { continue; }
                    if let Some(n) = self.named_at.get_mut(*x as usize) { n.0 = true; n.1 = true; }
                }
            }
        }
        self.imported = self.importing.iter().any(|p| own_code(p, self.ecosystem));
        self
    }

    /// `reach`: the packages that declare the technology or depend, through the repository's own packages, on one that
    /// does (a package whose ESLint config comes from a workspace config package).
    pub fn with_reach(mut self, reach: &'a [&'a str]) -> Self {
        self.reach = reach;
        self
    }

    /// Whether the path names one of the technology's packages: a directory, the base name's head or first word, or
    /// the extension equal to it, or to it plus `rc` (`.eslintrc`), or a prefix of it of 5 or more characters that
    /// ends inside a word (`tailwind` for tailwindcss, not `react` for react-icons).
    fn path_names(&self, path: &str) -> bool {
        let lower = path.to_ascii_lowercase();
        let (dirs, base) = lower.rsplit_once('/').unwrap_or(("", lower.as_str()));
        let bare = base.trim_start_matches('.');
        let head = bare.split('.').next().unwrap_or("");
        let word = head.split(['-', '_']).next().unwrap_or("");
        let ext = bare.rsplit_once('.').map_or("", |(_, x)| x);
        let mut segs = dirs.split('/').filter(|d| !d.is_empty()).map(|d| d.trim_start_matches('.')).chain([head, word, ext]);
        segs.any(|seg| {
            self.stems.iter().any(|s| {
                seg == s
                    || seg.strip_prefix(s.as_str()) == Some("rc")
                    || (seg.len() >= 5 && s.strip_prefix(seg).is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_alphanumeric())))
            })
        })
    }

    /// The files that name one of the technology's packages at a module position (import it, or configure it).
    pub fn importers(&self) -> impl Iterator<Item = &str> + '_ {
        self.importing.iter().copied()
    }

    /// Whether the path names one of the technology's packages (`path_names`): `.eslintrc.json`, `next.config.js`.
    pub fn names_path(&self, path: &str) -> bool {
        self.path_names(path)
    }

    #[cfg(test)]
    fn path_names_for_test(self) -> impl Fn(&str) -> bool {
        move |p| self.path_names(p)
    }

    /// `None` when the file cannot evidence the technology; else whether it is about it.
    pub fn file(&self, path: &str) -> Option<bool> {
        self.classify(path, (self.naming.contains(path), self.importing.contains(path)))
    }

    /// `file` for the path at index `x` of `Repo::paths`, once per file.
    fn file_at(&self, x: u32) -> Option<bool> {
        let path = self.paths.get(x as usize)?;
        let x = x as usize;
        let known = self.memo.borrow()[x];
        if known != 0 {
            return [None, Some(false), Some(true)][known as usize - 1];
        }
        let f = self.classify(path, self.named_at[x]);
        self.memo.borrow_mut()[x] = match f {
            None => 1,
            Some(false) => 2,
            Some(true) => 3,
        };
        f
    }

    /// Whether a file that can use the technology may be cited as evidence of it. A file that can use it only because
    /// its records name the file (`middleware.ts`, `route.tsx`, `manifest.ts`) is cited only inside a package that has
    /// the technology (`with_reach`): Expo Router's own `middleware.ts` is not Next.js's. Its hits still order the queue
    /// (eligibility, as measured by the release gate).
    fn citable(&self, x: u32) -> bool {
        let Some(path) = self.paths.get(x as usize) else { return false };
        let (named, imports) = self.named_at[x as usize];
        if named || self.owners.is_empty() || under(path, self.reach) || self.path_names(path) {
            return true;
        }
        let code = own_code(path, self.ecosystem);
        (code && imports) || (code && under(path, self.owners))
    }

    /// Whether code at `path` that does not import the technology (`imports`) is barred from evidencing it: a library
    /// the repository's code imports is used only where code imports it, so the same name in code that does not is
    /// that code's own or another module's (Effect's own `Random.next` beside fast-check's, a `method:` field in a
    /// uWebSockets adapter beside fastify's, `specifier.local` on another parser's AST). Naming the package only in a
    /// comment or string does not make a file an importer. A file the path or records name (`vite.config.ts`,
    /// `middleware.ts`) still counts, and technologies no code imports (globals, compilers, CLIs) keep the package
    /// rule. Such a file still orders the queue (`Evidence::used`).
    /// Whether `path` lies in the technology's own source: under a directory named for one of its packages that
    /// defines that module (a Python package's `__init__.py`, or a `package.json` with that name, `@scope/pkg` under
    /// `pkg/`), as a copied or patched library is (`_vendor/urllib3/` for urllib3). Code there defines the API, it does
    /// not use it. A Python package counts only at the top level of its tree: inside another package (`app/redis/`,
    /// `lfx_bundles/litellm/`) the directory is that package's module for the technology, an integration or a wrapper,
    /// whether or not it imports the technology (it may reach a proxy over HTTP).
    pub fn own_source(&self, path: &str) -> bool {
        let lower = path.to_ascii_lowercase();
        let mut end = 0;
        while let Some(i) = lower[end..].find('/') {
            let dir_end = end + i;
            let start = lower[..dir_end].rfind('/').map_or(0, |s| s + 1);
            let seg = &lower[start..dir_end];
            end = dir_end + 1;
            let last = |n: &String| n.rsplit('/').next().unwrap_or(n.as_str()) == seg;
            if !self.names.iter().any(last) {
                continue;
            }
            let dir = &path[..dir_end];
            if self.names.iter().any(|n| n == seg) && self.paths.binary_search(&format!("{dir}/__init__.py")).is_ok() {
                let parent = &path[..start.saturating_sub(1)];
                if parent.is_empty() || self.paths.binary_search(&format!("{parent}/__init__.py")).is_err() {
                    return true;
                }
            }
            let manifest = format!("{dir}/package.json");
            if let Some(t) = self.repo.and_then(|r| r.text(&manifest))
                && serde_json::from_str::<serde_json::Value>(t)
                    .ok()
                    .and_then(|v| v.get("name").and_then(|n| n.as_str()).map(|n| n.to_ascii_lowercase()))
                    .is_some_and(|n| self.names.contains(&n) && last(&n))
            {
                return true;
            }
        }
        false
    }

    fn borrowed(&self, path: &str, imports: bool) -> bool {
        self.imported
            && !imports
            && own_code(path, self.ecosystem)
            && !self.path_names(path)
            && !self.config_names.contains(&path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase())
    }

    /// Whether a qualified literal in application code that does not import the technology names the runtime's own
    /// global rather than the technology's API: its head (`document` in `document.cookie`) is bound nowhere in the
    /// file (`binds`), so the browser, Node or Python provides it there. A package implementing that platform API
    /// itself (a DOM emulator, a polyfill, a runtime shim) is reached only by code that imports or constructs it, or by
    /// tests and configuration that select it; a production file using the platform's own object is not its use.
    /// Tests, tooling and a file named for the technology keep the package rule (they may run inside it). Such a
    /// file still orders the queue (`Evidence::used`).
    fn platform_global(&self, path: &str, lit: &str, imports: bool, app: bool) -> bool {
        let lit = lit.trim_start_matches('.');
        if !app || imports || !lit.contains('.') || !own_code(path, self.ecosystem) || self.path_names(path) {
            return false;
        }
        if self.config_names.contains(&path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase()) {
            return false;
        }
        let Some(text) = self.repo.and_then(|r| r.text(path)) else { return false };
        // Each occurrence's root: `document` in `document.cookie`, `window` in `window.document.cookie`, `PIL` in
        // `PIL.Image.open` (a module the file imports, so not a global).
        let mut roots = text.match_indices(lit).filter(|(at, _)| !text[..*at].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$')).map(|(at, _)| {
            let mut start = at;
            while text[..start].ends_with('.') {
                let before = &text[..start - 1];
                let w = before.len() - before.chars().rev().take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '$').count();
                if w == before.len() {
                    break;
                }
                start = w;
            }
            text[start..].split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$')).next().unwrap_or("")
        }).peekable();
        roots.peek().is_some()
            && roots.all(|root| {
                root.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_' || c == '$')
                    && !matches!(root, "this" | "self" | "cls" | "super" | "import" | "new")
                    && !self.stems.iter().any(|s| s.eq_ignore_ascii_case(root))
                    && !binds(text, root)
            })
    }

    /// `named`: the file names a package (`naming_lits`), and whether at a module position (`module_naming`).
    fn classify(&self, path: &str, (named, imports): (bool, bool)) -> Option<bool> {
        if foreign_code(path, self.ecosystem) {
            return None;
        }
        let code = own_code(path, self.ecosystem);
        if self.path_names(path) || (code && imports) {
            return Some(true);
        }
        let base = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
        // A data file under tests or fixtures (a recorded scanner report, an API response) that names a package
        // describes it; it cannot call its API. Only a config file the technology reads (named for it, or by its
        // records) is its use there.
        if data_fixture(path) && !self.config_names.contains(&base) {
            return None;
        }
        if named || self.config_names.contains(&base) {
            return Some(false);
        }
        (code && under(path, self.owners)).then_some(false)
    }

    /// Whether a whole-token hit of `lit` in `path` (one of its `Hits::whole` files) shows the technology in use, by the
    /// rule evidence is shown with: the applied check.
    pub fn counts(&self, lit: &str, path: &str) -> bool {
        !self.borrowed(path, self.importing.contains(path))
            && !self.own_source(path)
            && self.file(path).is_some_and(|about| about || !plain_word(lit))
    }

    /// A literal's evidence in one pass over its hits (`by_path`: `role` is the path's own role, which `find`'s order
    /// already follows, so only the first file is asked).
    #[cfg(test)]
    pub fn evidence(&self, lit: &str, role: impl Fn(&str) -> Role, by_path: bool) -> Evidence {
        self.evidence_with(lit, role, by_path, false, |_| true)
    }

    /// `evidence` from files holding the whole literal: a dotted literal matched only by its tail (a plain word or
    /// not) is left out everywhere. For a deprecated key that word is often the successor's name (`browser.isolate`, replaced by
    /// `isolate`), so a tail match would cite the code that already moved.
    /// `evidence` from the files `keep` accepts; a file left out still orders the queue (`Evidence::used`).
    pub fn evidence_where(&self, lit: &str, role: impl Fn(&str) -> Role, by_path: bool, keep: impl Fn(&str) -> bool) -> Evidence {
        self.evidence_with(lit, role, by_path, false, keep)
    }

    #[cfg(test)]
    pub fn exact_evidence(&self, lit: &str, role: impl Fn(&str) -> Role, by_path: bool) -> Evidence {
        self.evidence_with(lit, role, by_path, true, |_| true)
    }

    /// `exact_evidence` from the files `keep` accepts (`live_site`: a deprecated literal in a comment, or kept as the
    /// fallback beside its replacement, is not live use). A file left out still orders the queue (`Evidence::used`).
    pub fn exact_evidence_where(&self, lit: &str, role: impl Fn(&str) -> Role, by_path: bool, keep: impl Fn(&str) -> bool) -> Evidence {
        self.evidence_with(lit, role, by_path, true, keep)
    }

    /// Whether the code file at `path` configures the technology or calls its API: it imports one of its packages, or is
    /// a config file named for it (`tsdown.config.ts`, `.eslintrc.js`). Not a path that only names it in a directory
    /// (`src/types/` for TypeScript), nor a generic file its records name (`index.ts`): a configuration option written
    /// there is another tool's or the application's own key.
    pub fn configures(&self, path: &str) -> bool {
        self.importing.contains(path) || config_tool(path).is_some_and(|t| self.path_names(&t))
    }

    /// Whether the file at `path` is one the technology runs from rather than imports: a config file named for it
    /// (`vite.config.ts`, `.eslintrc.json`), or a configuration-format file its records name (`tsconfig.json`). A
    /// compiler or build tool used only through such files is still used by the package holding them.
    pub fn runs_from(&self, path: &str) -> bool {
        const CONFIG_EXT: &[&str] = &["json", "jsonc", "json5", "yaml", "yml", "toml", "ini", "cfg"];
        let ext = path.rsplit_once('.').map_or("", |(_, x)| x).to_ascii_lowercase();
        config_tool(path).is_some_and(|t| self.path_names(&t)) || (self.record_named(path) && CONFIG_EXT.contains(&ext.as_str()))
    }

    /// Whether the technology's records name the file at `path` (`tsconfig.json`): a config file it reads.
    fn record_named(&self, path: &str) -> bool {
        self.config_names.contains(&path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase())
    }

    fn evidence_with(&self, lit: &str, role: impl Fn(&str) -> Role, by_path: bool, exact: bool, keep: impl Fn(&str) -> bool) -> Evidence {
        let plain = plain_word(lit);
        let ident = identifier(lit);
        let tails = self.hits.tail_only.get(lit);
        let by_tail = self.hits.by_tail.get(lit);
        let mut best: Vec<(bool, Role, usize, &str)> = Vec::with_capacity(4);
        let mut e = Evidence::default();
        let mut cited = 0;
        for (i, x) in self.hits.ix.get(lit).into_iter().flatten().enumerate() {
            let Some(about) = self.file_at(*x) else { continue };
            let tail_hit = by_tail.is_some_and(|t| t.contains(x));
            if exact && tail_hit {
                continue;
            }
            let p = &self.paths[*x as usize];
            // Vendored code, or the technology's own source checked into the repository, is not this repository using it.
            if role(p) == Role::Vendored || self.own_source(p) {
                continue;
            }
            let r = if by_path {
                if !e.used {
                    e.app = role(p) == Role::App;
                }
                Role::App
            } else {
                let r = role(p);
                e.app |= r == Role::App;
                r
            };
            e.used = true;
            if self.borrowed(p, self.named_at[*x as usize].1) {
                continue;
            }
            if self.repo.is_some() && self.platform_global(p, lit, self.named_at[*x as usize].1, role(p) == Role::App) {
                continue;
            }
            if tails.is_some_and(|t| t.contains(x)) || (!about && (plain || ((ident || tail_hit) && !self.record_named(p)))) {
                continue;
            }
            let key = (!about, r, i, p.as_str());
            // A deprecated literal counts every citable file, so a capped list can say how many it leaves out.
            let better = best.len() < 3 || key < best[2];
            if (better || exact) && self.citable(*x) && keep(p) {
                cited += 1;
                if better {
                    let at = best.partition_point(|k| *k < key);
                    best.insert(at, key);
                    best.truncate(3);
                }
            }
        }
        e.more = if exact { cited - best.len() } else { 0 };
        e.files = best.into_iter().map(|(not_about, _, _, p)| (p.to_string(), !not_about)).collect();
        e
    }
}

/// Whether `text` binds the identifier `id` itself: imports it (`import { id }`, `import * as id`, `from m import id`),
/// declares it (`const`, `let`, `var`, `function`, `class`, `def`, a destructuring pattern), or takes it as an arrow
/// function's parameter. An unbound name is a global the runtime provides (`platform_global`).
pub fn binds(text: &str, id: &str) -> bool {
    let b = text.as_bytes();
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'$';
    let decl = ["import", "const", "let", "var", "function", "class", "def", "as", "global"];
    text.match_indices(id).any(|(at, _)| {
        let end = at + id.len();
        if (at > 0 && word(b[at - 1])) || b.get(end).is_some_and(|c| word(*c)) {
            return false;
        }
        let before = &text[..at];
        let prev = before.trim_end().rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$')).next().unwrap_or("");
        if decl.contains(&prev) || text[end..].trim_start().starts_with("=>") || parameter(before, &text[end..]) {
            return true;
        }
        // Inside an import clause or a destructuring declaration, before its source or `=`.
        let mut from = before.len().saturating_sub(400);
        while !before.is_char_boundary(from) {
            from += 1;
        }
        let window = &before[from..];
        decl[..3].iter().filter_map(|k| {
            window.match_indices(k).filter(|(i, _)| {
                let wb = window.as_bytes();
                (*i == 0 || !word(wb[*i - 1])) && wb.get(i + k.len()).is_some_and(|c| !word(*c))
            }).last().map(|(i, _)| (i, *k))
        }).max_by_key(|(i, _)| *i).is_some_and(|(i, k)| {
            let seg = &window[i + k.len()..];
            let allowed = |c: char| c.is_ascii_alphanumeric() || c.is_whitespace() || "_$,{}[]:*(".contains(c);
            seg.chars().all(allowed) && (k == "import" || seg.contains(['{', '[']))
        })
    })
}

/// Whether an occurrence between `before` and `after` sits in a parameter list: of `function f(…)`, `def f(…)`, an
/// arrow function `(…) =>`, or a method `f(…) {` (not `if (…) {` and the like).
fn parameter(before: &str, after: &str) -> bool {
    let Some(open) = before.rfind('(') else { return false };
    let Some(close) = after.find(')') else { return false };
    if before[open..].contains([')', ';']) || after[..close].contains(['(', ';']) {
        return false;
    }
    let ident = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$';
    let head = before[..open].trim_end();
    let name = head.rsplit(|c: char| !ident(c)).next().unwrap_or("");
    let keyword = head[..head.len() - name.len()].trim_end().rsplit(|c: char| !ident(c)).next().unwrap_or("");
    let rest = after[close + 1..].trim_start();
    name == "function"
        || matches!(keyword, "function" | "def")
        || rest.starts_with("=>")
        || (!name.is_empty() && !matches!(name, "if" | "while" | "for" | "switch" | "catch" | "with" | "return") && rest.starts_with('{'))
}

/// Whether `path` is inside one of the package directories `dirs` (`.` is the root; none known: every file).
fn under(path: &str, dirs: &[&str]) -> bool {
    dirs.is_empty() || dirs.iter().any(|o| *o == "." || path.strip_prefix(*o).is_some_and(|rest| rest.starts_with('/')))
}

/// A literal's evidence for one technology (`Scope::evidence`).
#[derive(Debug, Default, Clone)]
pub struct Evidence {
    /// Up to three files that show it is used, files about the technology first, then by role, then in `find`'s
    /// order; each with whether it is about the technology.
    pub files: Vec<(String, bool)>,
    /// For a deprecated literal (`exact_evidence_where`): how many more files would be cited than `files` holds.
    pub more: usize,
    /// It occurs in a file that can use the technology, which is what orders the queue. A plain word counts too:
    /// ignoring it outside files about the technology lost a held-out key change in the release gate.
    pub used: bool,
    /// One of those files is application code.
    pub app: bool,
}

/// Text read as data rather than code (fixtures, corpora, recorded responses) when it sits in a test role.
const DATA_EXT: &[&str] = &["json", "jsonc", "json5", "yml", "yaml", "toml", "sql", "graphql", "gql", "html"];

/// Whether `path` is a data file (`DATA_EXT`) in a test or fixture role: text read as data, never code that calls an
/// API.
pub fn data_fixture(path: &str) -> bool {
    path_role(path) == Role::Test && DATA_EXT.contains(&path.rsplit_once('.').map(|(_, x)| x.to_ascii_lowercase()).unwrap_or_default().as_str())
}

/// Whether a whole-token hit shows the project already applies a change: application files, or tests that are code
/// (a fixture or data file holding a literal is not adoption; nor is tooling, documentation or vendored code).
pub fn counts_as_applied(role: Role, path: &str) -> bool {
    match role {
        Role::App => true,
        Role::Test => !DATA_EXT.contains(&path.rsplit_once('.').map(|(_, x)| x.to_ascii_lowercase()).unwrap_or_default().as_str()),
        _ => false,
    }
}

/// Lines either side of a deprecated literal within which its replacement makes the site a fallback (`live_site`):
/// `try { require('new') } catch { require('old') }`, `obj.newApi ? obj.newApi() : obj.oldApi()`.
pub const SITE_LINES: usize = 5;

/// How comments are written in a file, by extension: C-style (`//`, `/* */`) in the JS family and JSONC, `#` in
/// Python, YAML and TOML, block comments only in stylesheets.
#[derive(Clone, Copy, PartialEq)]
enum CommentStyle {
    CLike,
    Hash,
    Block,
    None,
}

/// A file's comment syntax; `.json` reads as JSONC (`tsconfig.json`, `.eslintrc.json` and editor settings allow `//`).
fn comment_style(path: &str) -> CommentStyle {
    let ext = path.rsplit_once('.').map(|(_, x)| x.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" | "mts" | "cts" | "vue" | "svelte" | "astro" | "json" | "jsonc" | "json5" | "prisma" | "graphql" | "gql" | "rs" => {
            CommentStyle::CLike
        }
        "py" | "pyi" | "yml" | "yaml" | "toml" => CommentStyle::Hash,
        "css" | "scss" => CommentStyle::Block,
        _ => CommentStyle::None,
    }
}

/// Byte ranges of `text` that are comments, skipping string literals (`'…'`, `"…"`, `` `…` ``, with escapes) so a URL
/// in a string is not a `//` comment. A lexer, not a parser: regular-expression literals are read as code.
fn comment_spans(path: &str, text: &str) -> Vec<(usize, usize)> {
    lex_spans(path, text).0
}

/// A string literal's content bytes and whether it interpolates code (`lex_spans`).
type StringSpan = (usize, usize, bool);

/// Comment spans (`comment_spans`) and string-literal spans of `text`: the bytes between the quotes of each literal that
/// closes (a stray apostrophe running to the line's end is none), and whether it interpolates code in `{…}` (a Python
/// f-string, a template literal). A Python triple quote (`"""…"""`, `'''…'''`) is one string across lines, so a
/// docstring's prose (`isn't`, `# not a comment`) neither opens another string nor a comment.
fn lex_spans(path: &str, text: &str) -> (Vec<(usize, usize)>, Vec<StringSpan>) {
    let style = comment_style(path);
    let mut out = vec![];
    let mut strings = vec![];
    if style == CommentStyle::None {
        return (out, strings);
    }
    let python = path.ends_with(".py") || path.ends_with(".pyi");
    let b = text.as_bytes();
    let mut i = 0;
    let line_end = |from: usize| text[from..].find('\n').map_or(b.len(), |n| from + n);
    // A Python string prefix holding `f` (`f"…"`, `rf'…'`) makes an f-string.
    let f_string = |at: usize| python && b[..at].iter().rev().take_while(|c| c.is_ascii_alphabetic()).any(|c| matches!(c, b'f' | b'F'));
    while i < b.len() {
        let c = b[i];
        let next = b.get(i + 1).copied();
        if path.ends_with(".rs") && c == b'\'' {
            // A character literal (`'x'`, `'\n'`, `'\''`, `'\u{1F600}'`) is a string; a lifetime or label (`'a`,
            // `'static`, `'outer:`) opens none, so `&'a serde_json::Value` stays code.
            let close = if next == Some(b'\\') {
                text.get(i + 3..line_end(i)).and_then(|rest| rest.find('\'')).map(|n| i + 3 + n)
            } else {
                text.get(i + 1..).and_then(|rest| rest.chars().next()).map(|ch| i + 1 + ch.len_utf8()).filter(|&at| b.get(at) == Some(&b'\''))
            };
            match close {
                Some(end) => {
                    strings.push((i + 1, end, false));
                    i = end + 1;
                }
                None => i += 1,
            }
            continue;
        }
        if path.ends_with(".rs") {
            let raw = if c == b'r' {
                Some(i)
            } else if c == b'b' && next == Some(b'r') {
                Some(i + 1)
            } else {
                None
            };
            if let Some(r) = raw {
                let mut quote = r + 1;
                while b.get(quote) == Some(&b'#') { quote += 1; }
                if b.get(quote) == Some(&b'\"') {
                    let hashes = quote - r - 1;
                    let from = quote + 1;
                    let mut close = from;
                    let found = loop {
                        let Some(rel) = text[close..].find('\"') else { break None };
                        let at = close + rel;
                        if b.get(at + 1..at + 1 + hashes).is_some_and(|xs| xs.iter().all(|x| *x == b'#')) {
                            break Some(at);
                        }
                        close = at + 1;
                    };
                    if let Some(end) = found {
                        strings.push((from, end, false));
                        i = end + 1 + hashes;
                        continue;
                    }
                }
            }
        }
        match c {
            b'\'' | b'"' if python && b.get(i + 1) == Some(&c) && b.get(i + 2) == Some(&c) => {
                let close = [c, c, c];
                let from = i + 3;
                let mut j = from;
                while j < b.len() && !b[j..].starts_with(&close) {
                    j += if b[j] == b'\\' { 2 } else { 1 };
                }
                let end = j.min(b.len());
                if end < b.len() {
                    strings.push((from, end, f_string(i)));
                }
                i = (end + 3).min(b.len());
            }
            b'\'' | b'"' | b'`' if style != CommentStyle::Block || c != b'`' => {
                let q = c;
                let interp = q == b'`' || f_string(i);
                i += 1;
                let from = i;
                while i < b.len() && b[i] != q {
                    // A quote's string ends at the line's end, except a template literal or a Python triple quote.
                    if b[i] == b'\n' && q != b'`' {
                        break;
                    }
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                if b.get(i) == Some(&q) {
                    strings.push((from, i, interp));
                }
                i += 1;
            }
            b'/' if style != CommentStyle::Hash && next == Some(b'*') => {
                let end = if path.ends_with(".rs") {
                    // Rust block comments nest. Treat the entire outer comment as comment text so an import-like
                    // sequence after an inner `*/` cannot become a false Cargo import hit.
                    let mut depth = 1usize;
                    let mut j = i + 2;
                    while j < b.len() {
                        if b.get(j..j + 2) == Some(b"/*") {
                            depth += 1;
                            j += 2;
                        } else if b.get(j..j + 2) == Some(b"*/") {
                            depth -= 1;
                            j += 2;
                            if depth == 0 { break; }
                        } else {
                            j += 1;
                        }
                    }
                    j
                } else {
                    text[i + 2..].find("*/").map_or(b.len(), |n| i + 2 + n + 2)
                };
                out.push((i, end));
                i = end;
            }
            b'/' if style == CommentStyle::CLike && next == Some(b'/') => {
                let end = line_end(i);
                out.push((i, end));
                i = end;
            }
            b'#' if style == CommentStyle::Hash => {
                let end = line_end(i);
                out.push((i, end));
                i = end;
            }
            _ => i += 1,
        }
    }
    (out, strings)
}

/// Whether `text` (the file at `path`) uses deprecated literal `lit` live at some site: an occurrence as a whole token
/// that is not in a comment and has none of `replacements` (the record's named successor) within `SITE_LINES` lines.
/// Code that loads the replacement and keeps the old API only as a fallback beside it, or a test exercising both, has
/// already moved. A file named `lit` (`middleware.ts`) is its use, and for a file-name literal (`file_name`) only it.
#[cfg(test)]
pub fn live_site(path: &str, text: &str, lit: &str, replacements: &[String]) -> bool {
    live_site_near(path, text, lit, replacements, None, false)
}

/// `live_site`, and with `context` (`Some`) a site counts only where one of those literals also occurs (whole token,
/// outside comments) within `SITE_LINES` lines: a namespace the technology's other APIs live under (`pytest.mark`,
/// `namespace_of`) says nothing about which of them is used, so it takes the record's specific literals beside it
/// (`@pytest.mark.tryfirst` above `def pytest_addoption`). `Some(&[])`: never.
///
/// `keyed`: the record's deprecated API is an object property or option key (`keyed_api`), so in JavaScript-family code
/// a site counts only where the identifier is written as a key or a member (`key_or_member`): a module-level
/// `const defaultOptions = {...}` and its references are a variable of the same name, not the property.
#[cfg(test)]
pub fn live_site_near(path: &str, text: &str, lit: &str, replacements: &[String], context: Option<&[String]>, keyed: bool) -> bool {
    live_site_under(path, text, lit, replacements, context, keyed, None)
}

/// `live_site_near`, and with `parent` (`Some`) a site counts only where it is written under that key (`under_key`): an
/// option value the record names as the option of one key (`as-needed` of ESLint's `radix`) is not that option under
/// another key in the same file (`'@stylistic/arrow-parens': ['error', 'as-needed']`).
pub fn live_site_under(path: &str, text: &str, lit: &str, replacements: &[String], context: Option<&[String]>, keyed: bool, parent: Option<&str>) -> bool {
    if parent.is_some_and(|k| !text.contains(k)) {
        return false;
    }
    if context.is_some_and(|c| c.is_empty()) {
        return false;
    }
    if is_file(path, lit) {
        return true;
    }
    if file_name(lit) {
        return false;
    }
    let comments = comment_spans(path, text);
    let in_comment = |at: usize| {
        let k = comments.partition_point(|(s, _)| *s <= at);
        k > 0 && at < comments[k - 1].1
    };
    let b = text.as_bytes();
    let wordish = |c: Option<&u8>| c.is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-' || *c >= 0x80);
    let sites = |needle: &str| -> Vec<usize> {
        let n = needle.as_bytes();
        let (first, last) = (n.first(), n.last());
        text.match_indices(needle)
            .filter(|(at, _)| {
                let before = at.checked_sub(1).and_then(|i| b.get(i));
                let after = b.get(at + n.len());
                (!wordish(first) || !wordish(before)) && (!wordish(last) || !wordish(after))
            })
            .map(|(at, _)| at)
            .filter(|at| !in_comment(*at))
            .collect()
    };
    let starts: Vec<usize> = text.match_indices('\n').map(|(i, _)| i).collect();
    let line_of = |at: usize| starts.partition_point(|&n| n < at);
    let near: Vec<usize> = replacements.iter().flat_map(|r| sites(r)).map(line_of).collect();
    let beside: Option<Vec<usize>> = context.map(|c| c.iter().flat_map(|x| sites(x)).map(line_of).collect());
    let keyed = keyed && js_code(path);
    let prefix = name_prefix(lit) && !style_file(path);
    sites(lit)
        .into_iter()
        .filter(|at| !keyed || key_or_member(b, *at, lit.len()))
        .filter(|at| !prefix || class_site(b, *at))
        .filter(|at| parent.is_none_or(|k| under_key(b, *at, k, !js_code(path))))
        .map(line_of)
        .filter(|l| beside.as_ref().is_none_or(|b| b.iter().any(|x| x.abs_diff(*l) <= SITE_LINES)))
        .any(|l| !near.iter().any(|r| r.abs_diff(l) <= SITE_LINES))
}

/// Whether `text` (the file at `path`) writes `needle` in code: an occurrence outside comments, and with `whole` one
/// with no identifier character on either side. A name in JSDoc prose or a commented-out example (`import handler
/// from '@tanstack/react-start/server-entry'` in a usage note) is not code that imports or calls it.
pub fn in_code(path: &str, text: &str, needle: &str, whole: bool) -> bool {
    if needle.is_empty() || !text.contains(needle) {
        return false;
    }
    let (comments, mut strings) = lex_spans(path, text);
    // A component file's markup is text, where an apostrophe (`Don't`) opens no string: no prose test there.
    let ext = path.rsplit_once('.').map(|(_, x)| x.to_ascii_lowercase()).unwrap_or_default();
    if matches!(ext.as_str(), "vue" | "svelte" | "astro") {
        strings.clear();
    }
    let in_comment = |at: usize| {
        let k = comments.partition_point(|(s, _)| *s <= at);
        k > 0 && at < comments[k - 1].1
    };
    let ident = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
    text.match_indices(needle).any(|(i, _)| {
        !in_comment(i)
            && (!whole || (!ident(text[..i].chars().next_back()) && !ident(text[i + needle.len()..].chars().next()) && !in_prose(text, &strings, i)))
    })
}

/// Whether byte `at` of `text` lies in a string literal (`strings`, from `lex_spans`) that reads as prose: one holding
/// whitespace (a message, a docstring), outside any `{…}` interpolation in it (an f-string's or template literal's
/// code). A key or path in quotes (`'loadPath'`, `"server.fs.deny"`) has no whitespace and stays code.
fn in_prose(text: &str, strings: &[StringSpan], at: usize) -> bool {
    let k = strings.partition_point(|(s, _, _)| *s <= at);
    let Some(&(s, e, interp)) = k.checked_sub(1).map(|k| &strings[k]) else { return false };
    if at >= e || !text[s..e].contains(char::is_whitespace) {
        return false;
    }
    let before = &text[s..at];
    !interp || before.matches('{').count() <= before.matches('}').count()
}

/// Whether `text` holds `lit` (or, for a qualified literal, its tail) outside comments: a file that writes a literal
/// only in comments (JSDoc prose, a commented-out example) is not using it. A key literal (`with:`) in
/// JavaScript-family code counts only as an object key (`key_or_member`), not inside a string (`"secret:with:colons"`).
pub fn written_outside_comments(path: &str, text: &str, lit: &str) -> bool {
    if let Some(key) = lit.strip_suffix(':').filter(|k| is_word(k) && js_code(path)) {
        return live_site_under(path, text, key, &[], None, true, None);
    }
    let live = |l: &str| live_site_under(path, text, l, &[], None, false, None);
    let tail = tail_of(lit);
    // A literal matched through another form (a subpath `./src/*` as `'vitest/src/`) is not judged here.
    let written = text.contains(lit) || tail.as_ref().is_some_and(|t| text.contains(t.as_str()));
    !written || live(lit) || tail.is_some_and(|t| live(&t))
}

/// Whether `lit` names a family of names by their common prefix (`start-` of a record's `start-*`): class, utility or
/// attribute names, which are written in markup and stylesheets, so in other code only a class context is its use
/// (`class_site`). A word or hyphenated word ending in `-`; not a flag or custom property (`--x`).
pub fn name_prefix(lit: &str) -> bool {
    lit.len() >= 3
        && lit.ends_with('-')
        && lit.starts_with(|c: char| c.is_ascii_alphabetic())
        && lit.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}

/// Whether `path` is a stylesheet (`STYLE_EXT`).
fn style_file(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, x)| STYLE_EXT.contains(&x.to_ascii_lowercase().as_str()))
}

/// Whether `s` (a string literal's content) reads as a class list: two or more space-separated tokens of class
/// characters, at least two of them compound (`-` or `:`: `flex start-0 md:px-2`), not prose or one name (`start-1`).
fn class_list(s: &str) -> bool {
    let toks: Vec<&str> = s.split_ascii_whitespace().collect();
    let classy = |t: &str| t.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_:/.[]!#%(),${}".contains(&c));
    toks.len() >= 2 && toks.iter().all(|t| classy(t)) && toks.iter().filter(|t| t.contains(['-', ':'])).count() >= 2
}

/// The string literals in `b[from..to]` (quotes on one line), contents only.
fn strings_in(b: &[u8], from: usize, to: usize) -> Vec<&str> {
    let (mut out, mut i) = (vec![], from);
    while i < to {
        let q = b[i];
        if matches!(q, b'\'' | b'"' | b'`')
            && let Some(k) = b[i + 1..to].iter().position(|x| *x == q || *x == b'\n')
                && b[i + 1 + k] == q
            {
                out.push(std::str::from_utf8(&b[i + 1..i + 1 + k]).unwrap_or(""));
                i += k + 2;
                continue;
            }
        i += 1;
    }
    out
}

/// Whether the occurrence at `at` is in a class context of markup or code: its string is a class list (`class_list`);
/// it is the value of an attribute or key named for classes (`class="…"`, `className={…}`, `:class`, `classes: {…}`),
/// directly or inside an expression there (`className={cn('a', x && 'start-0')}`); an argument of a call named for
/// classes (`clsx(…)`, `classList.add(…)`) or of one whose other arguments are class lists (`cn('flex px-2', …)`); or
/// on an `@apply` line. Within the enclosing statement, tag or 600 bytes; a lexer's view, like `under_key`. A test
/// recording `'start-1'` or `` `end-${id}` `` in an array is none of these.
fn class_site(b: &[u8], at: usize) -> bool {
    let line_start = b[..at].iter().rposition(|c| *c == b'\n').map_or(0, |i| i + 1);
    if b[line_start..at].windows(6).any(|w| w == b"@apply") {
        return true;
    }
    // Named for classes: `class` or its common abbreviation `cls` in the name (`className`, `clsx`, `btnCls`).
    let classy_name = |s: &[u8]| {
        let s = s.to_ascii_lowercase();
        s.windows(5).any(|w| w == b"class") || s.windows(3).any(|w| w == b"cls")
    };
    let ident_before = |end: usize| -> &[u8] {
        let mut e = end;
        while e > 0 && matches!(b[e - 1], b' ' | b'\t') {
            e -= 1;
        }
        if e > 0 && matches!(b[e - 1], b'\'' | b'"') {
            e -= 1;
        }
        let mut s = e;
        while s > 0 && (b[s - 1].is_ascii_alphanumeric() || matches!(b[s - 1], b'_' | b'-' | b'$' | b':' | b'.')) {
            s -= 1;
        }
        &b[s..e]
    };
    // The site's own string literal (quotes on its line).
    let mut j = at;
    if let Some(k) = b[line_start..at].iter().rposition(|c| matches!(c, b'\'' | b'"' | b'`')) {
        let q = b[line_start + k];
        let open = line_start + k;
        if let Some(e) = b[at..].iter().position(|c| *c == q || *c == b'\n')
            && b[at + e] == q
        {
            if class_list(std::str::from_utf8(&b[open + 1..at + e]).unwrap_or("")) {
                return true;
            }
            j = open;
        }
    }
    let lo = at.saturating_sub(600);
    let mut depth = 0usize;
    while j > lo {
        j -= 1;
        let c = b[j];
        match c {
            b'\'' | b'"' | b'`' => {
                if let Some(k) = b[lo..j].iter().rposition(|x| *x == c || *x == b'\n')
                    && b[lo + k] == c
                {
                    j = lo + k;
                }
            }
            b')' | b']' | b'}' => depth += 1,
            b'(' | b'[' | b'{' if depth > 0 => depth -= 1,
            b'(' => {
                if classy_name(ident_before(j)) {
                    return true;
                }
                let end = (j + 2000).min(b.len());
                let mut d = 0usize;
                let close = b[j..end].iter().position(|x| {
                    match x {
                        b'(' => d += 1,
                        b')' => d -= 1,
                        _ => {}
                    }
                    d == 0
                });
                if strings_in(b, j, close.map_or(end, |k| j + k)).into_iter().any(class_list) {
                    return true;
                }
            }
            b';' | b'<' if depth == 0 => return false,
            b'>' if depth == 0 && (j == 0 || b[j - 1] != b'=') => return false,
            b'=' | b':' if depth == 0 && !matches!(b.get(j + 1), Some(b'=' | b'>' | b':')) && (j == 0 || !matches!(b[j - 1], b'=' | b'!' | b'<' | b'>' | b':'))
                && classy_name(ident_before(j)) => {
                    return true;
                }
            _ => {}
        }
    }
    false
}

/// Whether `path` is JavaScript-family code (TypeScript, JSX, Vue, Svelte, Astro).
fn js_code(path: &str) -> bool {
    let ext = path.rsplit_once('.').map(|(_, x)| x.to_ascii_lowercase()).unwrap_or_default();
    matches!(ext.as_str(), "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" | "mts" | "cts" | "vue" | "svelte" | "astro")
}

/// Whether the token at `at` (`len` bytes) is written as an object key or a member: `name: …` or `'name': …` after `{`,
/// `,` or `;` (an object literal or a type's members), `{ name }` / `, name,` shorthand inside braces, or `x.name`. Not a binding
/// (`const name = …`, `const name: T`, a parameter `(name: T)`), a reference (`name.field`, `f(name)`) or a spread
/// (`...name`). A lexer's view: a ternary's `? name :` is not a key either.
fn key_or_member(b: &[u8], at: usize, len: usize) -> bool {
    let ws = |c: u8| c.is_ascii_whitespace();
    let prev_at = |mut i: usize| {
        while i > 0 && ws(b[i - 1]) {
            i -= 1;
        }
        i.checked_sub(1).map(|j| (j, b[j]))
    };
    let next_at = |mut i: usize| {
        while i < b.len() && ws(b[i]) {
            i += 1;
        }
        b.get(i).map(|c| (i, *c))
    };
    if at > 0 && b[at - 1] == b'.' && (at < 2 || b[at - 2] != b'.') {
        return true;
    }
    let (mut start, mut end) = (at, at + len);
    if let (Some(&q), Some(&q2)) = (at.checked_sub(1).and_then(|i| b.get(i)), b.get(end))
        && (q == b'\'' || q == b'"')
        && q2 == q
    {
        (start, end) = (at - 1, end + 1);
    }
    let Some((j, before)) = prev_at(start) else { return false };
    if !matches!(before, b'{' | b',' | b';') {
        return false;
    }
    // `${name}` in a template literal interpolates a value; it is no object.
    if before == b'{' && j > 0 && b[j - 1] == b'$' {
        return false;
    }
    match next_at(end) {
        Some((i, b'?')) => matches!(next_at(i + 1), Some((j, b':')) if b.get(j + 1) != Some(&b':')),
        Some((i, b':')) => b.get(i + 1) != Some(&b':'),
        Some((_, b',' | b'}')) => start == at && opener(b, start) == Some(b'{'),
        _ => false,
    }
}

/// The unmatched bracket before `at` (`{` of an object literal, `(` of a call's arguments), by counting brackets back.
/// Whether the value at `at` is written under the key `key`: one of the nearest three keys of the containers enclosing
/// it, innermost first, is `key` (quoted or not), within 4000 bytes. `'as-needed'` is under `radix` in
/// `radix: ['error', 'as-needed']`, `"radix": ["error", "as-needed"]` and a YAML `radix: [error, as-needed]`; not in
/// `'@stylistic/arrow-parens': ['error', 'as-needed']` beside `radix: 'error'`. A key ends at `:` (and at `=` when
/// `assign`: TOML, INI); a sibling's key (after a `,` or `;`) is skipped. A lexer's view; quoted strings are skipped.
fn under_key(b: &[u8], at: usize, key: &str, assign: bool) -> bool {
    let key_at = |end: usize| -> &[u8] {
        let mut e = end;
        while e > 0 && b[e - 1].is_ascii_whitespace() && b[e - 1] != b'\n' {
            e -= 1;
        }
        let quoted = e > 0 && matches!(b[e - 1], b'\'' | b'"');
        if quoted {
            e -= 1;
        }
        let mut s = e;
        while s > 0 && (b[s - 1].is_ascii_alphanumeric() || matches!(b[s - 1], b'_' | b'-' | b'$' | b'@' | b'/' | b'.')) {
            s -= 1;
        }
        &b[s..e]
    };
    let lo = at.saturating_sub(4000);
    let (mut depth, mut sibling, mut keys) = (0usize, false, 0);
    // From before the value's own opening quote.
    let mut j = if at > 0 && matches!(b[at - 1], b'\'' | b'"' | b'`') { at - 1 } else { at };
    while j > lo {
        j -= 1;
        let c = b[j];
        match c {
            b'\'' | b'"' | b'`' => {
                // The string's opening quote on the same line.
                if let Some(k) = b[lo..j].iter().rposition(|x| *x == c || *x == b'\n')
                    && b[lo + k] == c
                {
                    j = lo + k;
                }
            }
            b')' | b']' | b'}' => depth += 1,
            b'(' | b'[' | b'{' if depth > 0 => depth -= 1,
            b'(' | b'[' | b'{' => sibling = false,
            b',' | b';' if depth == 0 => sibling = true,
            b':' | b'=' if depth == 0 && !sibling && (c == b':' || assign) && b.get(j + 1) != Some(&c) && (j == 0 || b[j - 1] != c) => {
                if key_at(j) == key.as_bytes() {
                    return true;
                }
                keys += 1;
                if keys == 3 {
                    return false;
                }
                sibling = true;
            }
            _ => {}
        }
    }
    false
}

fn opener(b: &[u8], at: usize) -> Option<u8> {
    let mut depth = 0usize;
    for &c in b[..at].iter().rev() {
        match c {
            b')' | b']' | b'}' => depth += 1,
            b'(' | b'[' | b'{' if depth == 0 => return Some(c),
            b'(' | b'[' | b'{' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// The tool a config file is named for (`vite` for `vite.config.ts`, `prettier` for `.prettierrc.json`): the head of a
/// `<tool>.config.<ext>` or `.<tool>rc[.<ext>]` base name, lowercase.
pub fn config_tool(path: &str) -> Option<String> {
    let base = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    if let Some((head, _)) = base.trim_start_matches('.').split_once(".config.") {
        return Some(head.to_string()).filter(|h| !h.is_empty());
    }
    let head = base.strip_prefix('.')?.split('.').next()?.strip_suffix("rc")?;
    Some(head.to_string()).filter(|h| !h.is_empty())
}

/// The words of an identifier, lowercase, split at `_`, `-` and lower-to-upper case changes (`NextProxy` → `next`,
/// `proxy`; `HTTPServer` stays one word).
pub fn camel_words(id: &str) -> Vec<String> {
    let mut out = vec![];
    for part in id.split(|c: char| !c.is_ascii_alphanumeric()) {
        let mut cur = String::new();
        let mut prev_lower = false;
        for c in part.chars() {
            if c.is_ascii_uppercase() && prev_lower && !cur.is_empty() {
                out.push(std::mem::take(&mut cur).to_ascii_lowercase());
            }
            prev_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
            cur.push(c);
        }
        if !cur.is_empty() {
            out.push(cur.to_ascii_lowercase());
        }
    }
    out
}

/// Whether `text` imports, from one of `modules` (the technology's package names, or a subpath of one), a name with
/// one of `words` among its words (`camel_words`): `import { type NextProxy, NextResponse } from 'next/server'` for
/// Next.js's successor `proxy`. A file named for a deprecated convention that does so is already written against the
/// successor. JavaScript-family `import … from` statements only.
pub fn imports_successor(text: &str, modules: &[String], words: &[String]) -> bool {
    !words.is_empty() && imported_names(text, modules).iter().any(|n| camel_words(n).iter().any(|w| words.contains(w)))
}

/// The local names `text` imports from one of `modules` (a package name or a subpath of one), JavaScript-family
/// `import … from` statements: `streamText` from `import { streamText, type UIMessage } from 'ai'`; the alias of
/// `x as y`.
pub fn imported_names(text: &str, modules: &[String]) -> Vec<String> {
    let mut out = vec![];
    let mut rest = text;
    while let Some(i) = rest.find("from") {
        let after = rest[i + 4..].trim_start();
        let head = &rest[..i];
        rest = &rest[i + 4..];
        let Some(q) = after.chars().next().filter(|c| *c == '\'' || *c == '"') else { continue };
        let spec = after[1..].split(q).next().unwrap_or("");
        if !modules.iter().any(|m| spec == m || spec.strip_prefix(m.as_str()).is_some_and(|r| r.starts_with('/'))) {
            continue;
        }
        let Some(start) = head.rfind("import") else { continue };
        let names = &head[start + 6..];
        if names.contains(';') {
            continue;
        }
        let toks: Vec<&str> = names.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$')).filter(|n| !n.is_empty() && *n != "type").collect();
        let mut k = 0;
        while k < toks.len() {
            if toks.get(k + 1) == Some(&"as") {
                if let Some(alias) = toks.get(k + 2) {
                    out.push(alias.to_string());
                }
                k += 3;
            } else {
                out.push(toks[k].to_string());
                k += 1;
            }
        }
    }
    out
}

/// Whether `text` calls `lit` somewhere: the whole identifier followed by `(` (spaces allowed), not where it is
/// declared (`def`, `function`, `fn`, `func`). A record that writes its deprecated API as a call (`json_schema()`) is
/// about calls: the same word as a parameter, a keyword argument or a module path (`json_schema=…`,
/// `utils.json_schema`) is the code's own name.
pub fn called(text: &str, lit: &str) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$';
    text.match_indices(lit).any(|(i, _)| {
        let before = &text[..i];
        if before.chars().next_back().is_some_and(word) {
            return false;
        }
        let after = &text[i + lit.len()..];
        if after.chars().next().is_some_and(word) || !after.trim_start_matches([' ', '\t']).starts_with('(') {
            return false;
        }
        let prev = before.trim_end_matches([' ', '\t']).rsplit(|c: char| !word(c)).next().unwrap_or("");
        !matches!(prev, "def" | "function" | "fn" | "func")
    })
}

/// The number of arguments a record's literal written as a call with parameters (`cy.stub(object, name, fn)`) takes:
/// (required, at most; `None` for a rest parameter). Optional parameters are `name?` and the bracket notation
/// (`f(a[, b])`, `f([options])`). No arity: a call without parameters (`json_schema()`), an elided list (`f(...)`),
/// a keyword argument (`update_trace(public=True)`: about that argument, in a call of any length), a callee that is not
/// a (dotted) name, unbalanced parentheses (`require("url").parse()`) or anything that is not a call. These name the
/// API or one argument, not one of its signatures.
pub fn call_arity(lit: &str) -> Option<(usize, Option<usize>)> {
    let s = lit.replace('`', "");
    let s = s.trim().trim_end_matches(';');
    let open = s.find('(')?;
    let inner = s.strip_suffix(')')?[open + 1..].trim();
    let head = s[..open].trim().trim_start_matches("new ");
    let name = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$' || c == '.';
    if inner.is_empty() || head.is_empty() || !head.chars().all(name) || head.starts_with(|c: char| c == '.' || c.is_ascii_digit()) {
        return None;
    }
    let (mut params, mut cur, mut depth) = (Vec::<(String, bool)>::new(), String::new(), 0i32);
    let (mut cur_opt, mut opt_after) = (false, false);
    let chars: Vec<char> = inner.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        match c {
            '(' | '{' | '<' => depth += 1,
            ')' | '}' | '>' if chars.get(i.wrapping_sub(1)) != Some(&'=') => {
                depth -= 1;
                if depth < 0 {
                    return None;
                }
            }
            '[' if depth == 0 => {
                // `string[]` is a type; any other bracket at the top opens the optional parameters.
                if chars.get(i + 1) == Some(&']') {
                    cur.push(c);
                } else if cur.trim().is_empty() {
                    cur_opt = true;
                    opt_after = true;
                } else {
                    opt_after = true;
                }
                continue;
            }
            ']' if depth == 0 => {
                opt_after = false;
                if i > 0 && chars[i - 1] == '[' {
                    cur.push(c);
                }
                continue;
            }
            ',' if depth == 0 => {
                params.push((std::mem::take(&mut cur), cur_opt));
                cur_opt = opt_after;
                continue;
            }
            _ => {}
        }
        cur.push(c);
    }
    params.push((cur, cur_opt));
    if depth != 0 {
        return None;
    }
    let (mut min, mut max) = (0usize, Some(0usize));
    for (p, opt) in &params {
        let p = p.trim();
        if p.is_empty() || p == "..." || p == "…" {
            return None;
        }
        if p.starts_with("...") || p.starts_with('*') {
            max = None;
            continue;
        }
        if p.replace("=>", "").replace("==", "").contains('=') {
            return None;
        }
        max = max.map(|m| m + 1);
        let name = p.split(':').next().unwrap_or(p).trim();
        if !(*opt || name.ends_with('?')) {
            min += 1;
        }
    }
    Some((min, max))
}

/// Whether `text` calls `lit` with a number of arguments in `arity` (`call_arity`) somewhere: a removed signature
/// (`cy.stub(object, name, fn)`) is not used by calls of another arity (`cy.stub()`). A call whose arguments cannot be
/// counted (a spread, an unclosed list) counts.
pub fn called_with(text: &str, lit: &str, arity: (usize, Option<usize>)) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$';
    let b = text.as_bytes();
    text.match_indices(lit).any(|(i, _)| {
        let before = &text[..i];
        if before.chars().next_back().is_some_and(word) {
            return false;
        }
        let after = &text[i + lit.len()..];
        if after.chars().next().is_some_and(word) {
            return false;
        }
        let gap = after.len() - after.trim_start_matches([' ', '\t']).len();
        if !after[gap..].starts_with('(') {
            return false;
        }
        let prev = before.trim_end_matches([' ', '\t']).rsplit(|c: char| !word(c)).next().unwrap_or("");
        if matches!(prev, "def" | "function" | "fn" | "func") {
            return false;
        }
        let (mut j, mut depth, mut commas, mut any, mut last) = (i + lit.len() + gap + 1, 0i32, 0usize, false, b' ');
        let mut quote: Option<u8> = None;
        while j < b.len() {
            let c = b[j];
            if let Some(q) = quote {
                if c == b'\\' {
                    j += 2;
                    continue;
                }
                if c == q {
                    quote = None;
                }
                j += 1;
                continue;
            }
            match c {
                b'\'' | b'"' | b'`' => quote = Some(c),
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' if depth > 0 => depth -= 1,
                b')' => break,
                b',' if depth == 0 => commas += 1,
                // A spread (`...args`, `*args`) passes an unknown number of arguments.
                b'.' | b'*' if depth == 0 && (!any || last == b',') && (c == b'*' || text[j..].starts_with("...")) => return true,
                _ => {}
            }
            if !c.is_ascii_whitespace() {
                any = true;
                last = c;
            }
            j += 1;
        }
        if j >= b.len() {
            return true;
        }
        let n = if !any { 0 } else if last == b',' { commas } else { commas + 1 };
        n >= arity.0 && arity.1.is_none_or(|m| n <= m)
    })
}

/// Whether `text` defines `lit` itself (`def from_orm`, `function onFinish`, `class Foo`): a name the file declares is
/// the repository's own API, so its uses there are not uses of a library's API of the same name (phoenix's strawberry
/// `@classmethod def from_orm` for pydantic's deprecated `BaseModel.from_orm`).
pub fn defines(text: &str, lit: &str) -> bool {
    let lit = lit.strip_prefix('.').unwrap_or(lit);
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$';
    !lit.is_empty()
        && text.match_indices(lit).any(|(i, _)| {
            let before = &text[..i];
            let after = &text[i + lit.len()..];
            if before.chars().next_back().is_some_and(word) || after.chars().next().is_some_and(word) {
                return false;
            }
            let line = &before[before.rfind('\n').map_or(0, |n| n + 1)..];
            if method_head(line) && method_body(after) {
                return true;
            }
            if !before.ends_with([' ', '\t']) {
                return false;
            }
            let prev = before.trim_end_matches([' ', '\t']).rsplit(|c: char| !word(c)).next().unwrap_or("");
            matches!(prev, "def" | "function" | "fn" | "func" | "class")
        })
}

/// JavaScript: byte ranges of `text` inside the parentheses of a function's parameter list: `(…)` followed by a body or
/// an arrow, with a return type between them or not, and not a statement's condition. Brackets in `skip` (comments and
/// strings) are text.
fn js_param_spans(text: &str, skip: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let b = text.as_bytes();
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'$';
    let mut stack: Vec<usize> = vec![];
    let mut out = vec![];
    for (i, c) in b.iter().enumerate() {
        if !matches!(c, b'(' | b')') || skip.iter().any(|&(s, e)| s <= i && i < e) {
            continue;
        }
        if *c == b'(' {
            stack.push(i);
            continue;
        }
        let Some(open) = stack.pop() else { continue };
        let head = text[..open].trim_end();
        let kw = head.rsplit(|c: char| !c.is_ascii() || !word(c as u8)).next().unwrap_or("");
        if matches!(kw, "if" | "for" | "while" | "switch" | "catch" | "with" | "return" | "await") {
            continue;
        }
        let after = text[i + 1..].trim_start();
        let bodied = if let Some(ty) = after.strip_prefix(':') {
            // A return type runs to the body on its own line, or to the arrow.
            let line = ty.split('\n').next().unwrap_or("");
            !line.contains(';') && (line.trim_end().ends_with('{') || line.contains("=>"))
        } else {
            after.starts_with('{') || after.starts_with("=>")
        };
        if bodied {
            out.push((open + 1, i));
        }
    }
    out
}

/// Whether a JavaScript file's `lit` is only a binding of its own: a function parameter (`lineNumber: number`,
/// `lineNumber => …`) or a local (`const baseUrl = …`), not imported, and written nowhere as a member (`loc.lineNumber`),
/// a key (`{ lineNumber: 1 }`, `{ 'lineNumber': 1 }`) or a shorthand key (`{ baseUrl }`), which are how a library's
/// property or option is reached. A destructured parameter (`({ page }) =>`) binds the library's own object, so it is
/// no declaration. A form it cannot read (`const a = 1, lineNumber = 2`) stays a site.
pub fn own_binding(path: &str, text: &str, lit: &str) -> bool {
    let lit = lit.strip_prefix('.').unwrap_or(lit);
    if lit.is_empty() || !own_code(path, "npm") || import_source(text, lit).is_some() {
        return false;
    }
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$';
    let (comments, strings) = lex_spans(path, text);
    let strings: Vec<(usize, usize)> = strings.iter().map(|&(s, e, _)| (s, e)).collect();
    let within = |spans: &[(usize, usize)], i: usize| spans.iter().any(|&(s, e)| s <= i && i < e);
    let skip: Vec<(usize, usize)> = comments.iter().chain(strings.iter()).copied().collect();
    let spans = js_param_spans(text, &skip);
    let mut declared = false;
    for (i, _) in text.match_indices(lit) {
        let (before, after) = (&text[..i], &text[i + lit.len()..]);
        if before.chars().next_back().is_some_and(word) || after.chars().next().is_some_and(word) || within(&comments, i) {
            continue;
        }
        let quote = before.chars().next_back().filter(|c| matches!(c, '\'' | '"'));
        if within(&strings, i) {
            // The whole string as a key names the property itself.
            if quote.is_some_and(|q| after.strip_prefix(q).is_some_and(|a| a.trim_start().starts_with(':'))) {
                return false;
            }
            // A member read in a template's `${…}`.
            if before.ends_with('.') && !before.ends_with("...") {
                return false;
            }
            continue;
        }
        let prev = before.trim_end().chars().next_back();
        let next = after.trim_start().chars().next();
        let kw = before.trim_end().rsplit(|c: char| !word(c)).next().unwrap_or("");
        if let Some(&(open, _)) = spans.iter().find(|&&(s, e)| s <= i && i < e)
            && (matches!(prev, Some('(' | ',')) || before.ends_with("..."))
            && matches!(next, Some(':' | ',' | ')' | '=' | '?'))
        {
            // Inside `{ … }` or `[ … ]` it is destructured; a default before it, closed again, is not.
            let depth = text[open..i].chars().fold(0i32, |d, c| match c {
                '{' | '[' => d + 1,
                '}' | ']' => d - 1,
                _ => d,
            });
            if depth == 0 {
                declared = true;
                continue;
            }
        }
        if prev != Some('.') && after.trim_start().starts_with("=>") {
            declared = true;
            continue;
        }
        if matches!(kw, "const" | "let" | "var") && before.ends_with([' ', '\t']) {
            declared = true;
            continue;
        }
        let keyed = next == Some(':') && matches!(prev, Some('{' | ','));
        let shorthand = matches!(prev, Some('{' | ',')) && matches!(next, Some('}' | ','));
        if prev == Some('.') || keyed || shorthand {
            return false;
        }
    }
    declared
}

/// Whether JavaScript `text` imports package `name` or a path inside it: `from 'm'`, `import 'm'`, `require('m')`,
/// `import('m')`, as the whole module specifier, outside comments. In Python `name` is the module: an absolute `import`
/// or `from` statement of it or a submodule, aliased or not, or a load by name (`import_module("m")`); a relative import
/// is the repository's own module of that name.
pub fn imports_package(path: &str, text: &str, name: &str) -> bool {
    if own_code(path, "pypi") {
        let comments = comment_spans(path, text);
        let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
        let call = |n: &str| text.match_indices(n).any(|(i, _)| !text[..i].ends_with(word) && !comments.iter().any(|&(s, e)| s <= i && i < e));
        let loaded = ["import_module(", "__import__(", "find_spec("].iter().any(|at| ['\'', '"'].iter().any(|q| call(&format!("{at}{q}{name}{q}")) || call(&format!("{at}{q}{name}."))));
        return loaded || crate::pypi::import_roots(text).iter().any(|r| r.eq_ignore_ascii_case(name));
    }
    let comments = comment_spans(path, text);
    ['\'', '"', '`'].iter().any(|q| {
        [format!("{q}{name}{q}"), format!("{q}{name}/")].iter().any(|needle| {
            text.match_indices(needle.as_str()).any(|(i, _)| {
                let head = text[..i].trim_end();
                !comments.iter().any(|&(s, e)| s <= i && i < e) && (head.ends_with("from") || head.ends_with("import") || head.ends_with("require(") || head.ends_with("import(") || head.ends_with("require.resolve("))
            })
        })
    })
}

/// Python: byte ranges of `text` that are parameter lists, a `def`'s parenthesised list (`def f(errors, **extra)`, over
/// several lines too) and a `lambda`'s names up to its colon. A name written there is the function's own parameter.
/// `def`/`lambda` in a comment or string opens none, and brackets inside a quoted default (`sep=")"`) are text.
fn py_param_spans(text: &str, comments: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let b = text.as_bytes();
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let in_comment = |at: usize| comments.iter().any(|&(s, e)| s <= at && at < e);
    // Whether `at` is inside a one-line string: an odd number of unescaped quotes of one kind before it on its line.
    let quoted = |at: usize| {
        let line = &b[text[..at].rfind('\n').map_or(0, |n| n + 1)..at];
        [b'\'', b'"'].iter().any(|q| line.iter().enumerate().filter(|&(k, c)| c == q && (k == 0 || line[k - 1] != b'\\')).count() % 2 == 1)
    };
    let mut out = vec![];
    for kw in ["def", "lambda"] {
        for (i, _) in text.match_indices(kw) {
            let end = i + kw.len();
            if (i > 0 && word(b[i - 1])) || b.get(end).is_none_or(|c| word(*c)) || in_comment(i) || quoted(i) {
                continue;
            }
            if kw == "lambda" {
                if let Some(n) = text[end..].find([':', '\n']) {
                    out.push((end, end + n));
                }
                continue;
            }
            let Some(open) = text[end..].find(['(', ':', '\n']).map(|n| end + n).filter(|&o| b[o] == b'(') else { continue };
            let mut depth = 0usize;
            let mut quote: Option<u8> = None;
            let mut k = open;
            let mut close = b.len();
            while k < b.len() {
                let c = b[k];
                match quote {
                    Some(_) if c == b'\\' => k += 1,
                    Some(q) if c == q || c == b'\n' => quote = None,
                    Some(_) => {}
                    None if c == b'\'' || c == b'"' => quote = Some(c),
                    None if c == b'#' => k = text[k..].find('\n').map_or(b.len(), |n| k + n).saturating_sub(1),
                    None if matches!(c, b'(' | b'[' | b'{') => depth += 1,
                    None if matches!(c, b')' | b']' | b'}') => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            close = k;
                            break;
                        }
                    }
                    None => {}
                }
                k += 1;
            }
            out.push((open, close));
        }
    }
    out
}

/// Whether a bare name a record cites can be its site in Python code at `path`. A keyword or parameter name
/// (`model_name`, `**extra`) is the record's only where the file uses the API the record's subject names (`list_models`,
/// `FastAPI`), not where it only defines a name of that spelling; and only as a call's argument or another use, not as
/// a parameter the file declares (`def _failed_load_slice(errors, **extra)`, `def _normalize(model_name)`). Other
/// files, other literals (qualified names, calls of the subject itself) and a subject that is prose are unchanged.
///
/// A keyword argument the record is about (its literal written `regex=`, or its `facet` naming the keyword: `inplace` of
/// `DataFrame.query`, `api_key` of `options`) is its site only as a keyword argument of a call of the subject's own
/// member (`df.query(…, inplace=True)`): the same keyword passed to another call (`df.drop(inplace=True)`,
/// `s.str.replace(…, regex=False)`, the constructor `Elasticsearch(api_key=…)`) or declared as a parameter is not.
pub fn py_keyword_site(path: &str, text: &str, lit: &str, subject: &str, facet: Option<&str>) -> bool {
    if !path.ends_with(".py") {
        return true;
    }
    let name = lit.trim().trim_matches('`').trim_start_matches('*').trim_end_matches('=').trim();
    if !is_word(name) || !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
        return true;
    }
    let keyword = !lit.trim().starts_with('*')
        && (lit.trim().trim_matches('`').ends_with('=') || facet.is_some_and(|f| f.trim().trim_matches('`').trim_end_matches('=') == name));
    if keyword {
        let s = subject.trim().trim_matches('`').trim_end_matches("()");
        let s = s.rsplit('.').next().unwrap_or(s);
        if s.len() >= 3 && is_word(s) && s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && !s.eq_ignore_ascii_case(name) {
            // Comments and plain strings (a docstring's `df.query(inplace=True)` example) are no call; an f-string's
            // interpolated code is.
            let (mut skip, strings) = lex_spans(path, text);
            skip.extend(strings.into_iter().filter(|&(_, _, interp)| !interp).map(|(s, e, _)| (s, e)));
            return keyword_passed_to(text, s, name, &skip);
        }
    }
    let comments = comment_spans(path, text);
    let params = py_param_spans(text, &comments);
    let within = |spans: &[(usize, usize)], at: usize| spans.iter().any(|&(s, e)| s <= at && at < e);
    let word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
    let sites = |w: &str| -> Vec<usize> {
        text.match_indices(w)
            .map(|(i, _)| i)
            .filter(|&i| !word(text[..i].chars().next_back()) && !word(text[i + w.len()..].chars().next()) && !within(&comments, i))
            .collect()
    };
    if !sites(name).into_iter().any(|i| !within(&params, i)) {
        return false;
    }
    let s = subject.trim().trim_matches('`').trim_end_matches("()");
    let s = s.rsplit('.').next().unwrap_or(s);
    if s.len() < 3 || !is_word(s) || !s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') || s.eq_ignore_ascii_case(name) {
        return true;
    }
    sites(s).into_iter().filter(|&i| !within(&params, i)).any(|i| {
        let prev = text[..i].trim_end_matches([' ', '\t']);
        let kw = prev.rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).next().unwrap_or("");
        !(prev.len() < i && matches!(kw, "def" | "class"))
    })
}

/// Whether `text` calls `callee` (a whole word, not where it is defined) passing keyword argument `kw` at the call's own
/// level (`callee(a, kw=1)`; not `callee(f(kw=1))`, not `kw == 1`). A callee inside `skip` (comments, plain strings)
/// is no call; strings inside the argument list are skipped.
fn keyword_passed_to(text: &str, callee: &str, kw: &str, skip: &[(usize, usize)]) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let b = text.as_bytes();
    text.match_indices(callee).any(|(i, _)| {
        let before = &text[..i];
        if before.chars().next_back().is_some_and(word)
            || skip.iter().any(|&(s, e)| s <= i && i < e)
        {
            return false;
        }
        let after = &text[i + callee.len()..];
        if after.chars().next().is_some_and(word) {
            return false;
        }
        let gap = after.len() - after.trim_start_matches([' ', '\t']).len();
        if !after[gap..].starts_with('(') {
            return false;
        }
        let prev = before
            .trim_end_matches([' ', '\t'])
            .rsplit(|c: char| !word(c))
            .next()
            .unwrap_or("");
        if matches!(prev, "def" | "class") {
            return false;
        }
        let (mut j, mut depth, mut start) = (i + callee.len() + gap + 1, 0i32, true);
        let mut quote: Option<u8> = None;
        while j < b.len() {
            let c = b[j];
            if let Some(q) = quote {
                if c == b'\\' {
                    j += 2;
                    continue;
                }
                if c == q {
                    quote = None;
                }
                j += 1;
                continue;
            }
            if start && depth == 0 && !c.is_ascii_whitespace() && c != b'#' {
                start = false;
                let rest = &text[j..];
                if let Some(r) = rest.strip_prefix(kw)
                    && !r.chars().next().is_some_and(word)
                {
                    let r = r.trim_start_matches([' ', '\t']);
                    if r.starts_with('=') && !r.starts_with("==") {
                        return true;
                    }
                }
            }
            match c {
                b'\'' | b'"' => quote = Some(c),
                b'#' => {
                    while j < b.len() && b[j] != b'\n' {
                        j += 1;
                    }
                    continue;
                }
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' if depth > 0 => depth -= 1,
                b')' => return false,
                b',' if depth == 0 => start = true,
                _ => {}
            }
            j += 1;
        }
        false
    })
}

/// Whether every whole-token site of qualified literal `lit` in `text` (outside comments) is the qualifier of a longer
/// member (`pytest.mark` in `@pytest.mark.asyncio`): the file uses the namespace for one of its members, never the
/// literal itself. A file with no site is not.
pub fn only_as_namespace(path: &str, text: &str, lit: &str) -> bool {
    if !qualified_name(lit) {
        return false;
    }
    let comments = comment_spans(path, text);
    let word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
    let mut any = false;
    for (i, _) in text.match_indices(lit) {
        let after = &text[i + lit.len()..];
        if word(text[..i].chars().next_back()) || text[..i].ends_with('.') || word(after.chars().next()) || comments.iter().any(|&(s, e)| s <= i && i < e) {
            continue;
        }
        if !after.strip_prefix('.').is_some_and(|m| m.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')) {
            return false;
        }
        any = true;
    }
    any
}

/// Whether `text` writes namespace `lit` (`only_as_namespace`) beside one of the record's specific literals `context`:
/// a decorator (`@pytest.mark.tryfirst`) where the definition it decorates names one (`def pytest_addoption`), since
/// that is what the decorator applies to (a `pytest_plugins` line above `@pytest.mark.asyncio` is not); any other site
/// where one occurs on the same line (the statement the qualified member belongs to).
pub fn namespace_beside(path: &str, text: &str, lit: &str, context: &[String]) -> bool {
    let comments = comment_spans(path, text);
    let in_comment = |at: usize| comments.iter().any(|&(s, e)| s <= at && at < e);
    let ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut starts = vec![0];
    starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));
    let lines: Vec<&str> = text.lines().collect();
    // Whether line `n` writes one of `context` in code.
    let has = |n: usize| {
        let line = lines[n];
        context.iter().any(|c| {
            line.match_indices(c.as_str()).any(|(i, _)| !line[..i].ends_with(ident) && !line[i + c.len()..].starts_with(ident) && !in_comment(starts[n] + i))
        })
    };
    for (n, line) in lines.iter().enumerate() {
        let Some(k) = line.find(lit) else { continue };
        if in_comment(starts[n] + k) {
            continue;
        }
        if line.trim_start().starts_with('@') {
            // The definition it decorates: the next `def`/`class` line, past other decorators, a multi-line
            // decorator's arguments, blank lines and comments.
            let def = (n + 1..lines.len()).find(|&m| {
                let l = lines[m].trim_start();
                ["def ", "async def ", "class "].iter().any(|k| l.starts_with(k))
            });
            if def.is_some_and(has) {
                return true;
            }
        } else if has(n) {
            // Any other site (`pytestmark = pytest.mark.usefixtures(…)`) applies to its own statement only: a record
            // literal on a nearby line (`pytest_plugins = [...]`) is another statement.
            return true;
        }
    }
    false
}

/// Whether a line up to a name holds only what may open a method or object-key definition there: indentation and
/// modifiers (`async`, `static`, `get`, a generator's `*`).
fn method_head(line: &str) -> bool {
    line.split_whitespace().all(|w| matches!(w, "async" | "static" | "get" | "set" | "public" | "private" | "protected" | "override" | "*"))
}

/// Whether the text after a name defines it as a method or an object key holding a function: `(params) {`,
/// `(params): T {`, `: function`, `: (params) =>`. An object of handlers keyed by a library's names (a Babel visitor's
/// `CallExpression(path) {`) is the file's own code: it reads none of the API a record names under the same word.
fn method_body(after: &str) -> bool {
    let opens = |tail: &str| tail.starts_with('{') || (tail.starts_with(':') && tail.ends_with('{') && !tail.contains(['=', ';']));
    let line = after.split('\n').next().unwrap_or("");
    if let Some(rest) = line.strip_prefix('(') {
        let mut depth = 1usize;
        for (i, c) in rest.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return opens(rest[i + 1..].trim());
                    }
                }
                _ => {}
            }
        }
        // Parameters over several lines: a definition when the line holding the closing `)` opens a body.
        return after.split('\n').skip(1).take(12).find(|l| l.trim_start().starts_with(')')).is_some_and(|l| opens(l.trim().trim_start_matches(')').trim()));
    }
    let Some(rest) = line.trim_start().strip_prefix(':') else { return false };
    let rest = rest.trim_start();
    rest.starts_with("function") || rest.starts_with("async ") || (rest.starts_with('(') && rest.contains("=>"))
}

/// The callee of the call whose argument list holds byte `at` directly or inside an object literal passed to it:
/// `new Chat<T>({ onFinish })` gives `Chat`, `streamText({ system })` gives `streamText`, `f(x, key=1)` gives `f`.
/// A dotted callee gives its last name (`pydantic.TypeAdapter(...)`: `TypeAdapter`).
fn enclosing_call(text: &str, at: usize) -> Option<String> {
    let b = text.as_bytes();
    let mut depth = 0usize;
    let mut braces = 0usize;
    let mut open = None;
    for j in (at.saturating_sub(30000)..at).rev() {
        match b[j] {
            b'}' | b')' | b']' => depth += 1,
            b'{' | b'(' | b'[' if depth > 0 => depth -= 1,
            b'{' if braces == 0 => braces += 1,
            b'(' => {
                open = Some(j);
                break;
            }
            _ if depth == 0 && matches!(b[j], b'{' | b'[' | b';') => return None,
            _ => {}
        }
    }
    callee_before(&text[..open?])
}

/// The name called just before `head`'s end (`new Chat<T>`, `TypeAdapter[list[int]]`, `x.f`): its last word.
fn callee_before(head: &str) -> Option<String> {
    let mut call = head.trim_end();
    if call.ends_with('>') {
        call = call.rsplit_once('<').map_or(call, |(h, _)| h).trim_end();
    }
    if call.ends_with(']') {
        let mut depth = 0usize;
        let mut cut = None;
        for (j, c) in call.char_indices().rev() {
            match c {
                ']' => depth += 1,
                '[' => {
                    depth -= 1;
                    if depth == 0 {
                        cut = Some(j);
                        break;
                    }
                }
                _ => {}
            }
        }
        call = call[..cut?].trim_end();
    }
    let name: String = call.chars().rev().take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '$').collect::<Vec<_>>().into_iter().rev().collect();
    (!name.is_empty() && !name.starts_with(|c: char| c.is_ascii_digit())).then_some(name)
}

/// The class a site of `lit` at byte `i` belongs to, when the code says so: the constructor whose arguments carry it
/// (`new Chat({ onFinish })`), or for a member access the receiver's constructor or declared type
/// (`TypeAdapter(X).json_schema()`, `a = TypeAdapter(X)` / `a: TypeAdapter` then `a.json_schema()`). Only a class
/// name (capitalised) is an owner: a plain function call (`expect(x).toBeCalled()`) says nothing about the receiver.
fn site_owner(text: &str, i: usize) -> Option<String> {
    let before = text[..i].trim_end_matches([' ', '\t']);
    let owner = if let Some(recv) = before.strip_suffix('.') {
        let recv = recv.trim_end();
        if recv.ends_with(')') {
            let b = recv.as_bytes();
            let mut depth = 0usize;
            let mut open = None;
            for j in (recv.len().saturating_sub(4000)..recv.len()).rev() {
                match b[j] {
                    b')' | b']' | b'}' => depth += 1,
                    b'(' | b'[' | b'{' => {
                        depth -= 1;
                        if depth == 0 {
                            open = Some(j);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            callee_before(&recv[..open?])?
        } else {
            let var: String = recv.chars().rev().take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '$').collect::<Vec<_>>().into_iter().rev().collect();
            if var.is_empty() || var.starts_with(|c: char| c.is_ascii_uppercase()) {
                return None;
            }
            declared_type(text, &var)?
        }
    } else {
        enclosing_call(text, i)?
    };
    owner.starts_with(|c: char| c.is_ascii_uppercase()).then_some(owner)
}

/// The class a variable is built from or annotated with: `v = Name(`, `v = new Name<T>(`, `v: Name`.
fn declared_type(text: &str, var: &str) -> Option<String> {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$';
    text.match_indices(var).find_map(|(i, _)| {
        if text[..i].chars().next_back().is_some_and(|c| word(c) || c == '.' || c == '"' || c == '\'') {
            return None;
        }
        let after = &text[i + var.len()..];
        if after.chars().next().is_some_and(word) {
            return None;
        }
        let after = after.trim_start_matches([' ', '\t']);
        let rhs = if let Some(r) = after.strip_prefix(':') {
            r
        } else {
            let r = after.strip_prefix('=').filter(|r| !r.starts_with(['=', '>']))?.trim_start_matches([' ', '\t']);
            r.strip_prefix("new ").unwrap_or(r)
        };
        let rhs = rhs.trim_start_matches([' ', '\t']);
        let name: String = rhs.chars().take_while(|c| word(*c) || *c == '.').collect();
        let name = name.rsplit('.').next().unwrap_or("").to_string();
        let next = rhs[name.len().min(rhs.len())..].chars().next();
        (!name.is_empty() && (after.starts_with(':') || matches!(next, Some('(' | '[' | '<')) || rhs.contains(&format!("{name}(")))).then_some(name)
    })
}

/// The module `text` imports `name` from (`import { Chat } from "@ai-sdk/react"`, `from pydantic import TypeAdapter`,
/// `from x import (\n  A,\n  B,\n)`), when it does.
pub fn import_source(text: &str, name: &str) -> Option<String> {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$';
    let names_has = |s: &str| s.split(|c: char| !word(c)).any(|w| w == name);
    let mut rest = text;
    while let Some(i) = rest.find("from") {
        let head = &rest[..i];
        let after = &rest[i + 4..];
        rest = after;
        if head.chars().next_back().is_some_and(word) || after.chars().next().is_some_and(word) {
            continue;
        }
        let after = after.trim_start();
        if let Some(q) = after.chars().next().filter(|c| *c == '\'' || *c == '"') {
            // JavaScript: `import … from 'm'`.
            let Some(start) = head.rfind("import") else { continue };
            let names = &head[start + 6..];
            if !names.contains(';') && names_has(names) {
                return after[1..].split(q).next().map(str::to_string);
            }
        } else if head.is_empty() || head.ends_with('\n') || head.trim_end_matches([' ', '\t']).ends_with('\n') {
            // Python: `from m import a, b` or `from m import (a,\n b)`.
            let module: String = after.chars().take_while(|c| word(*c) || *c == '.').collect();
            let tail = after[module.len()..].trim_start_matches([' ', '\t']);
            let Some(names) = tail.strip_prefix("import") else { continue };
            let names = names.trim_start_matches([' ', '\t']);
            let names = if let Some(p) = names.strip_prefix('(') { p.split(')').next().unwrap_or("") } else { names.lines().next().unwrap_or("") };
            if names.split(',').any(|n| n.split_whitespace().last() == Some(name)) && !module.is_empty() {
                return Some(module);
            }
        }
    }
    None
}

/// Whether some whole-word site of `lit` in `text` can be the record's API: not one that belongs to a class `text`
/// imports from an installed package (`installed(module)`) other than the classes and calls the record names
/// (`context`). `new Chat({ onFinish })` with `Chat` from `@ai-sdk/react` is not the AI SDK's `streamText` option, and
/// `TypeAdapter(X).json_schema()` is not `BaseModel.json_schema()`. An owner the code cannot place (a local class, a
/// parameter, a plain call) keeps the site. Import lines are module paths, not sites.
pub fn scoped_site(text: &str, lit: &str, context: &[String], installed: &dyn Fn(&str) -> bool) -> bool {
    let lit = lit.strip_prefix('.').unwrap_or(lit);
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$';
    let mut any = false;
    for (i, _) in text.match_indices(lit) {
        if text[..i].chars().next_back().is_some_and(word) || text[i + lit.len()..].chars().next().is_some_and(word) {
            continue;
        }
        // A module path in an import (`from pydantic.json_schema import …`) names a module, not the API.
        let line = text[..i].rsplit('\n').next().unwrap_or("").trim_start();
        if line.starts_with("from ") || line.starts_with("import ") {
            continue;
        }
        any = true;
        let foreign = site_owner(text, i).is_some_and(|o| {
            !context.contains(&o) && import_source(text, &o).is_some_and(|m| !m.starts_with('.') && installed(&m))
        });
        if !foreign {
            return true;
        }
    }
    !any
}

/// Whether `text` (JavaScript-family code) writes `lit` as a key of an object literal passed straight to a function it
/// imports from one of `modules`: `streamText({ model, system: prompt })` with `streamText` from `ai`. A plain-word
/// option (`system`) is too common to show its API anywhere else; here the call names whose option it is.
pub fn call_key(text: &str, lit: &str, modules: &[String]) -> bool {
    let names = imported_names(text, modules);
    if names.is_empty() {
        return false;
    }
    let b = text.as_bytes();
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'$';
    let mut from = 0;
    while let Some(i) = text[from..].find(lit).map(|i| i + from) {
        from = i + lit.len();
        if (i > 0 && word(b[i - 1])) || b.get(from).is_some_and(|c| word(*c)) {
            continue;
        }
        let line = text[..i].rsplit('\n').next().unwrap_or("").trim_start();
        if line.contains("//") || line.starts_with('*') {
            continue;
        }
        let tail = text[from..].trim_start_matches([' ', '\t']);
        if !(tail.starts_with(':') || tail.starts_with("?:")) || !matches!(text[..i].trim_end().bytes().last(), Some(b'{' | b',')) {
            continue;
        }
        // The object's opening brace, then the call it is the first argument of: `name(` or `name<T>(` before it.
        let mut depth = 0usize;
        let mut at = None;
        for j in (i.saturating_sub(4000)..i).rev() {
            match b[j] {
                b'}' | b')' | b']' => depth += 1,
                b'{' | b'(' | b'[' if depth > 0 => depth -= 1,
                b'{' => {
                    at = Some(j);
                    break;
                }
                b'(' | b'[' => break,
                _ => {}
            }
        }
        let Some(open) = at else { continue };
        let before = text[..open].trim_end();
        let Some(call) = before.strip_suffix('(') else { continue };
        let call = call.trim_end();
        let call = if call.ends_with('>') { call.rsplit_once('<').map_or(call, |(h, _)| h) } else { call };
        let callee: String = call.bytes().rev().take_while(|c| word(*c)).map(char::from).collect::<Vec<_>>().into_iter().rev().collect();
        if names.contains(&callee) {
            return true;
        }
    }
    false
}

/// Whether `lit` is a bare file name (`middleware.ts`, `next.config.js`): no directory, no whitespace, and a text file
/// extension. Such a literal is a file convention of the technology: only the file itself is its use, never the name
/// written inside other content (`./src/plugins/og.middleware.ts` in an Astro config).
pub fn file_name(lit: &str) -> bool {
    !lit.contains(['/', '\\']) && !lit.contains(char::is_whitespace) && lit.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.trim_start_matches('.').is_empty() && TEXT_EXT.contains(&ext.to_ascii_lowercase().as_str())
    })
}

/// Whether `path` is the file `lit` names (its base name, or the path itself).
pub fn is_file(path: &str, lit: &str) -> bool {
    let base = path.rsplit('/').next().unwrap_or(path);
    base.eq_ignore_ascii_case(lit) || path.eq_ignore_ascii_case(lit) || path.to_ascii_lowercase().ends_with(&format!("/{}", lit.to_ascii_lowercase()))
}

/// Whether `lit` is a qualified name: identifiers joined by `.` (`pytest.mark`, `config.inicfg`), not a file name
/// (`middleware.ts`, `next.config.js`) and not a member written alone (`.extend`).
pub fn qualified_name(lit: &str) -> bool {
    let parts: Vec<&str> = lit.split('.').collect();
    parts.len() >= 2
        && parts.iter().all(|p| is_word(p) && !p.starts_with(|c: char| c.is_ascii_digit()))
        && !TEXT_EXT.contains(&parts[parts.len() - 1].to_ascii_lowercase().as_str())
}

/// Whether `name` names a member of the qualified name `ns`, or something under one (`pytest.mark.parametrize`,
/// `@pytest.mark.xfail(strict=True)` under `pytest.mark`): `ns.` then an identifier that is not a file extension
/// (`next.config.js` is a file, not a member of `next.config`).
pub fn member_of(name: &str, ns: &str) -> bool {
    let Some(rest) = name.strip_prefix('@').unwrap_or(name).strip_prefix(ns).and_then(|r| r.strip_prefix('.')) else { return false };
    let member: String = rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$').collect();
    !member.is_empty() && !member.starts_with(|c: char| c.is_ascii_digit()) && !TEXT_EXT.contains(&member.to_ascii_lowercase().as_str())
}

const LOCKFILES: &[&str] = &["package-lock.json", "npm-shrinkwrap.json", "pnpm-lock.yaml", "yarn.lock", "bun.lock"];
const MAX_BYTES: u64 = 400_000;

/// The repository's text, file by file (paths relative to the root, `/`-separated, sorted), and every file name.
#[derive(Debug, Default)]
pub struct Repo {
    pub files: Vec<(String, String)>,
    /// Python requirements files (`pypi::requirements_project`), apart from `files`: a manifest, not evidence of use.
    pub requirements: Vec<(String, String)>,
    /// Every file's relative path and base name, including files whose text is not read.
    pub names: BTreeSet<String>,
    /// Every file's relative path, sorted.
    pub paths: Vec<String>,
    /// The root `.gitattributes` linguist lines, in file order (the last match wins, as in Git).
    attrs: Vec<(Gitignore, Role)>,
    /// Each path's `.gitattributes` role once: matching is a glob set per line, asked for every hit file of every
    /// technology.
    attr_roles: Mutex<HashMap<String, Option<Role>>>,
    /// Directories holding a pinned copy of a published package (`pinned_copies`): vendored, wherever they are.
    copies: Vec<String>,
}

/// What a file is for, from conventions every repository shares (no per-technology list): application code first,
/// then the roles whose hits are weaker evidence of production use (tests and fixtures; scripts, CI, deployment and
/// development tooling; examples; documentation; generated; vendored). Ordered from most to least application-like.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Role {
    App,
    Test,
    Tooling,
    Example,
    Docs,
    Generated,
    Vendored,
}

/// A path's role from directory and file-name conventions (GitHub Linguist's vendored/documentation/generated
/// conventions, plus the common test, fixture, evaluation, script, CI and deployment layouts). The least
/// application-like role any segment gives wins: `scripts/eval/data.json` is tooling, `examples/app/test/x.ts` an
/// example. Other dot-directories (`.github`, `.devcontainer`, `.pulumi-config`) hold tooling, not application code.
pub fn path_role(path: &str) -> Role {
    let lower = path.to_ascii_lowercase();
    let segs: Vec<&str> = lower.split('/').collect();
    let (file, dirs) = segs.split_last().expect("split yields one segment");
    let mut role = Role::App;
    for (i, d) in dirs.iter().enumerate() {
        let r = match *d {
            // Linguist's `vendor/` and pip's `_vendor/` convention (pip, setuptools, poetry-core and their copies) at any
            // depth: a third-party library's own source checked in, not application code.
            "third_party" | "third-party" | "thirdparty" | "bower_components" | "vendor" | "vendors" | "_vendor" => Role::Vendored,
            "generated" | "__generated__" => Role::Generated,
            // Linguist anchors `docs/` at the root: `app/docs/page.tsx` is a route, not documentation.
            "docs" | "doc" if i == 0 => Role::Docs,
            "documentation" => Role::Docs,
            "examples" | "example" | "samples" | "sample" | "demo" | "demos" | ".storybook" | "stories" => Role::Example,
            "scripts" | "script" | "deploy" | "deployment" | "deployments" | "infra" | "infrastructure" | "k8s" | "kubernetes"
            | "helm" | "terraform" => Role::Tooling,
            "test" | "tests" | "__tests__" | "spec" | "specs" | "__mocks__" | "mocks" | "__fixtures__" | "fixtures" | "fixture"
            | "testdata" | "test-data" | "test_data" | "unittests" | "unittest" | "e2e" | "cypress" | "playwright" | "eval" | "evals" | "bench" | "benches"
            | "benchmark" | "benchmarks" => Role::Test,
            d if d.ends_with("-tests") || d.ends_with("_tests") || d.ends_with("-test") || d.ends_with("_test") => Role::Test,
            d if d.starts_with('.') => Role::Tooling,
            _ => Role::App,
        };
        role = role.max(r);
    }
    let f = *file;
    let by_name = if f.contains(".min.") || f.contains(".generated.") || f.ends_with("_pb2.py") || f.ends_with(".pb.go") {
        Role::Generated
    } else if f.contains(".stories.") {
        Role::Example
    } else if f.contains(".test.") || f.contains(".spec.") || f.contains("_test.") || f.starts_with("test_") || f.ends_with("_spec.rb") {
        Role::Test
    } else {
        Role::App
    };
    role.max(by_name)
}

/// The linguist lines of a `.gitattributes` file: `linguist-vendored`, `-generated` and `-documentation` set a role;
/// unsetting one (`-linguist-vendored`, `linguist-vendored=false`) marks the path as application code.
fn read_attrs(root: &Path) -> Vec<(Gitignore, Role)> {
    let Ok(text) = std::fs::read_to_string(root.join(".gitattributes")) else { return vec![] };
    let mut out = vec![];
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let mut parts = line.split_whitespace();
        let Some(pattern) = parts.next() else { continue };
        let mut role = None;
        for a in parts {
            let (unset, name) = match a.strip_prefix('-') {
                Some(n) => (true, n),
                None => match a.split_once('=') {
                    Some((n, v)) => (v == "false", n),
                    None => (false, a),
                },
            };
            let r = match name {
                "linguist-vendored" => Role::Vendored,
                "linguist-generated" => Role::Generated,
                "linguist-documentation" => Role::Docs,
                _ => continue,
            };
            role = Some(if unset { Role::App } else { r });
        }
        let Some(role) = role else { continue };
        let mut b = GitignoreBuilder::new(root);
        if b.add_line(None, pattern).is_ok()
            && let Ok(g) = b.build()
        {
            out.push((g, role));
        }
    }
    out
}

/// The role a `.gitattributes` linguist line gives a path (the last match wins), for a reader without a `Repo`.
pub fn attr_roles(root: &Path) -> impl Fn(&str) -> Option<Role> {
    let attrs = read_attrs(root);
    move |path| attrs.iter().rev().find(|(g, _)| g.matched_path_or_any_parents(path, false).is_ignore()).map(|(_, r)| *r)
}

impl Repo {
    /// A read file's text (`files` is sorted by path).
    pub fn text(&self, path: &str) -> Option<&str> {
        self.files.binary_search_by(|(p, _)| p.as_str().cmp(path)).ok().map(|i| self.files[i].1.as_str())
    }

    /// A file's role: the last matching `.gitattributes` linguist line, else the path's conventions.
    pub fn role(&self, path: &str) -> Role {
        self.role_for(path, &[])
    }

    /// A file's role for one technology: relative to the deepest of `owners` (directories of packages whose manifest
    /// declares the technology) that contains it, so a package's own code is application code for what it declares
    /// whatever its directory is called (`docs/` holding its own Next.js app). `.gitattributes` lines still win.
    pub fn role_for(&self, path: &str, owners: &[&str]) -> Role {
        if !self.attrs.is_empty() {
            let mut memo = self.attr_roles.lock().unwrap_or_else(|e| e.into_inner());
            let attr = *memo.entry(path.to_string()).or_insert_with(|| {
                self.attrs.iter().rev().find(|(g, _)| g.matched_path_or_any_parents(path, false).is_ignore()).map(|(_, r)| *r)
            });
            if let Some(r) = attr {
                return r;
            }
        }
        // A manifest inside a vendored tree describes the copy (pip's `_vendor/vendor.txt`), not application code.
        let full = path_role(path);
        if full == Role::Vendored || self.copies.iter().any(|c| path.strip_prefix(c.as_str()).is_some_and(|rest| rest.starts_with('/'))) {
            return Role::Vendored;
        }
        let rel = owners
            .iter()
            .filter(|o| **o != "." && path.strip_prefix(**o).is_some_and(|rest| rest.starts_with('/')))
            .max_by_key(|o| o.len())
            .map_or(path, |o| &path[o.len() + 1..]);
        path_role(rel)
    }

    pub fn collect(root: &Path) -> Repo {
        let mut r = Repo { attrs: read_attrs(root), ..Repo::default() };
        // The reads, most of the time on a large repository, run on every core once the walk has listed the files.
        let mut to_read: Vec<(String, std::path::PathBuf)> = vec![];
        let mut pin_lists: Vec<(String, std::path::PathBuf)> = vec![];
        for e in walker(root).flatten() {
            if !e.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let Ok(rel) = e.path().strip_prefix(root) else { continue };
            let rel = rel.to_string_lossy().replace('\\', "/");
            let base = e.file_name().to_string_lossy().to_string();
            r.names.insert(rel.clone());
            r.names.insert(base.clone());
            r.paths.push(rel.clone());
            // Text read: source and configuration (package.json scripts included), not lockfiles or prose.
            let ext = base.rsplit_once('.').map(|(_, x)| x.to_ascii_lowercase()).unwrap_or_default();
            // Example env files only: a real `.env` may hold secrets (its text is never printed, but no need to read it).
            let dotenv = matches!(base.as_str(), ".env.example" | ".env.sample" | ".env.template" | ".env.dist");
            if ext == "txt" && e.metadata().is_ok_and(|m| m.len() <= 16 * 1024) {
                pin_lists.push((rel.clone(), e.path().to_path_buf()));
            }
            if crate::pypi::requirements_project(e.path()).is_some() && e.metadata().is_ok_and(|m| m.len() <= MAX_BYTES)
                && let Ok(t) = std::fs::read_to_string(e.path())
            {
                r.requirements.push((rel.clone(), t));
            }
            if LOCKFILES.contains(&base.as_str()) || !(TEXT_EXT.contains(&ext.as_str()) || dotenv) {
                continue;
            }
            if e.metadata().map(|m| m.len() > MAX_BYTES).unwrap_or(true) {
                continue;
            }
            to_read.push((rel, e.path().to_path_buf()));
        }
        let texts = par_map(&to_read, |(_, p)| std::fs::read_to_string(p).ok());
        r.files = to_read.into_iter().zip(texts).filter_map(|((rel, _), t)| t.map(|t| (rel, t))).collect();
        r.files.sort_by(|a, b| a.0.cmp(&b.0));
        r.requirements.sort_by(|a, b| a.0.cmp(&b.0));
        r.paths.sort();
        r.copies = pinned_copies(&r.paths, &pin_lists);
        r
    }
}

/// Directories that are pinned copies of published packages, the vendoring convention (pip's `_vendor/vendor.txt`,
/// pipenv's `patched/patched.txt`): a text file listing only exact pins (`name==version`) beside a directory that
/// defines the pinned module (`<name>/__init__.py`). A requirements file pinning its dependencies has no such
/// directory beside it: a package of the same name would shadow the installed one.
fn pinned_copies(paths: &[String], lists: &[(String, std::path::PathBuf)]) -> Vec<String> {
    let mut out = vec![];
    for (rel, file) in lists {
        let parent = rel.rsplit_once('/').map_or("", |(d, _)| d);
        let prefix = if parent.is_empty() { String::new() } else { format!("{parent}/") };
        let has_package = |name: &str| paths.binary_search(&format!("{prefix}{name}/__init__.py")).is_ok();
        // Read only a list whose directory holds a Python package at all.
        let from = paths.partition_point(|p| p.as_str() < prefix.as_str());
        if !paths[from..].iter().take_while(|p| p.starts_with(&prefix)).any(|p| p[prefix.len()..].matches('/').count() == 1 && p.ends_with("/__init__.py")) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(file) else { continue };
        let mut pins = vec![];
        let mut only_pins = true;
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let Some((name, version)) = line.split_once("==") else {
                only_pins = false;
                break;
            };
            let name = name.split('[').next().unwrap_or("").trim();
            if name.is_empty() || version.trim().is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) {
                only_pins = false;
                break;
            }
            pins.push(name.to_ascii_lowercase().replace(['-', '.'], "_"));
        }
        if !only_pins {
            continue;
        }
        for name in pins {
            if has_package(&name) {
                out.push(format!("{prefix}{name}"));
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// `f` over `items` on every core, results in order.
fn par_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(16);
    if threads < 2 || items.len() < 64 {
        return items.iter().map(&f).collect();
    }
    let chunk = items.len().div_ceil(threads);
    std::thread::scope(|scope| {
        let handles: Vec<_> = items.chunks(chunk).map(|c| scope.spawn(|| c.iter().map(&f).collect::<Vec<R>>())).collect();
        handles.into_iter().flat_map(|h| h.join().expect("worker thread")).collect()
    })
}

/// A search literal as written in a record, cleaned: trailing call parentheses, `/N` suffixes, backticks and
/// quotes removed; shorter than 4 characters is dropped (`fw_spike._lits`).
/// Whether `lit` only loads one of the packages `names` (`from 'chat'`, `require("chat")`, `'chat'`), the whole
/// package rather than an API, entry point or subpath of it.
pub fn loads_only(lit: &str, names: &[String]) -> bool {
    let mut x = lit.trim();
    for p in ["from ", "import(", "import ", "require.resolve(", "require("] {
        if let Some(r) = x.strip_prefix(p) {
            x = r;
            break;
        }
    }
    let x = x.trim().trim_matches(|c: char| c == '\'' || c == '"' || c == '`' || c == '(' || c == ')' || c == ';' || c.is_whitespace());
    names.iter().any(|n| n == x)
}

pub fn clean_lit(s: &str) -> Option<String> {
    api_name(s).filter(|x| x.chars().count() >= 4)
}

/// A record's literal as an API name, the way `clean_lit` reads it but of any length: for comparing what two records
/// name (open's `url` option), not for searching code.
pub fn api_name(s: &str) -> Option<String> {
    let mut x = s.replace('`', "");
    if let Some(i) = x.find('(')
        && (x.ends_with(')') || x.ends_with('(')) {
            x.truncate(i);
        }
    if let Some((head, tail)) = x.rsplit_once('/')
        && !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
            x = head.to_string();
        }
    let x = x.trim().trim_matches(['\'', '"']).to_string();
    (!x.is_empty()).then_some(x)
}

fn is_word(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

/// The external module `text` binds the name a literal starts with to, when it does: the qualifier of `httpx.AsyncClient`
/// (`import httpx`), or a bare or member name imported by name (`HttpClientRequest` from `effect/http`, `new Agent` with
/// `Agent` from `undici`). Relative imports and names `text` does not import give `None`: a local re-export or a value
/// the code cannot place keeps whatever it is.
pub fn binding_module(text: &str, lit: &str) -> Option<String> {
    let s = lit.trim().trim_start_matches("new ").trim_start_matches(['.', '<', '@']);
    let head: String = s.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '$').collect();
    if head.is_empty() || head.len() == s.len() && !identifier(&head) && !head.starts_with(|c: char| c.is_ascii_uppercase()) {
        // A bare plain word (`transport`) is any code's own name; only a qualifier, an identifier or a class is placed.
        return None;
    }
    let qualified = s[head.len()..].starts_with('.');
    if qualified && relative_alias(text, &head) {
        return None;
    }
    let module = if qualified { module_aliases(text).get(&head.to_ascii_lowercase()).cloned() } else { None };
    module.or_else(|| import_source(text, &head)).filter(|m| !m.starts_with('.') && !m.is_empty())
}

/// Whether `text` binds `name` by a relative Python import (`from . import httpx as hx`, `from .client import hx`): the
/// local module of that name, not the installed package.
fn relative_alias(text: &str, name: &str) -> bool {
    text.lines().map(str::trim).filter_map(|l| l.strip_prefix("from .")).filter_map(|r| r.split_once(" import ")).any(|(_, names)| {
        names.trim_matches(['(', ')', ' ']).split(',').any(|p| p.split_whitespace().last().is_some_and(|q| q.eq_ignore_ascii_case(name)))
    })
}

/// Whether `text` sets the configuration key `key` to `value` (`"esModuleInterop": false`, `esModuleInterop: false`,
/// `esModuleInterop = false`, `--esModuleInterop false`), ignoring quotes and case of the value.
pub fn sets_value(text: &str, key: &str, value: &str) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$' || c == '-';
    let value = value.trim_matches(['"', '\'']);
    text.match_indices(key).any(|(i, _)| {
        // A `-` before the key is only the `--` of a flag (`--esModuleInterop`), not part of another key (`--no-esModuleInterop`).
        let before = &text[..i];
        let flag = before.strip_suffix("--").filter(|b| !b.chars().next_back().is_some_and(word));
        if flag.is_none() && before.chars().next_back().is_some_and(word) {
            return false;
        }
        let rest = text[i + key.len()..].trim_start_matches(['"', '\'']);
        if rest.starts_with(word) {
            return false;
        }
        let rest = rest.trim_start_matches([' ', '\t']);
        let rest = rest.strip_prefix([':', '=']).unwrap_or(rest).trim_start_matches([' ', '\t', '"', '\'']);
        rest.get(..value.len()).is_some_and(|v| v.eq_ignore_ascii_case(value)) && !rest[value.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// The configuration values a record's terms pin a key to (`"esModuleInterop": false`, `--esModuleInterop false`):
/// key → values. A term of one key and one plain value only (no call, path or prose).
pub fn pinned_values(terms: &[String]) -> Vec<(String, String)> {
    let ident = |s: &str| !s.is_empty() && s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    let mut out = vec![];
    for t in terms {
        let t = t.trim().trim_matches('`');
        let (k, v) = if let Some(r) = t.strip_prefix("--") {
            match r.split_once(' ') {
                Some((k, v)) => (k, v),
                None => continue,
            }
        } else if let Some((k, v)) = t.split_once([':', '=']) {
            (k, v)
        } else {
            continue;
        };
        let (k, v) = (k.trim().trim_matches(['"', '\'']), v.trim().trim_matches(['"', '\'']));
        let value_ok = matches!(v.to_ascii_lowercase().as_str(), "true" | "false" | "null" | "none") || (!v.is_empty() && v.chars().all(|c| c.is_ascii_digit() || c == '.'));
        if ident(k) && value_ok {
            out.push((k.to_string(), v.to_string()));
        }
    }
    out
}

/// The last segment after `.`, `:` or `#`, used as a token when at least 6 characters (`fw_spike._hit`).
fn tail_of(lit: &str) -> Option<String> {
    let t = lit.rsplit(['.', ':', '#']).next()?;
    (t.chars().count() >= 6 && t != lit && is_word(t)).then(|| t.to_string())
}

/// The modules `text` binds to names, lowercase name → the module's root (`import numpy as np`: `np` → `numpy`;
/// `import torch.nn`: `torch` → `torch`; `from m import numpy as _np`: `_np` → `numpy`; `import * as z from 'zod'`,
/// `import R from 'react'`, `const x = require('m')`: the package).
fn module_aliases(text: &str) -> HashMap<String, String> {
    let ident = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
    let js_root = |m: &str| {
        let mut parts = m.split('/');
        let first = parts.next().unwrap_or("");
        if first.starts_with('@') { format!("{first}/{}", parts.next().unwrap_or("")) } else { first.to_string() }.to_ascii_lowercase()
    };
    let mut out = HashMap::new();
    for line in text.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("import ").filter(|r| !r.contains(['\'', '"', '{', '('])) {
            // Python `import a.b as x, c`.
            for part in rest.split(',') {
                let mut w = part.split_whitespace();
                let module = w.next().unwrap_or("");
                let root = module.split('.').next().unwrap_or("").to_ascii_lowercase();
                let name = match (w.next(), w.next()) {
                    (Some("as"), Some(a)) => a.to_ascii_lowercase(),
                    _ => root.clone(),
                };
                if ident(&root) && ident(&name) {
                    out.insert(name, root);
                }
            }
        } else if let Some(rest) = line.strip_prefix("from ").filter(|r| !r.starts_with(['\'', '"'])) {
            // Python `from m import Y as Q`: `Q` is `Y` (often a module, `numpy as _np`).
            let Some((_, names)) = rest.split_once(" import ") else { continue };
            for part in names.trim_matches(['(', ')', ' ']).split(',') {
                let mut w = part.split_whitespace();
                if let (Some(y), Some("as"), Some(q)) = (w.next(), w.next(), w.next())
                    && ident(y)
                    && ident(q)
                {
                    out.insert(q.to_ascii_lowercase(), y.to_ascii_lowercase());
                }
            }
        } else if line.starts_with("import ") || line.contains("require(") {
            // JavaScript: a default or namespace import, or a required module bound to a name.
            let Some(q) = line.find(['\'', '"']) else { continue };
            let module = line[q + 1..].split(['\'', '"']).next().unwrap_or("");
            if module.starts_with('.') || module.is_empty() {
                continue;
            }
            let head = &line[..q];
            let name = if let Some(h) = head.strip_prefix("import ") {
                let h = h.trim().trim_end_matches("from").trim().trim_end_matches(',');
                let h = h.strip_prefix("* as ").unwrap_or(h).split(',').next().unwrap_or("").trim();
                h.to_string()
            } else {
                head.split('=').next().unwrap_or("").split_whitespace().last().unwrap_or("").to_string()
            };
            if ident(&name) {
                out.insert(name.to_ascii_lowercase(), js_root(module));
            }
        }
    }
    out
}

/// Whether `q` (a module root, lowercase) is the module the qualifier `r` names: itself, what `r` is bound to, or a
/// root `r` abbreviates (same first letter, then its letters in order: `np` for numpy, `pd` for pandas, `z` for zod).
fn qualifier_is(r: &str, r_module: &str, q: &str) -> bool {
    let q = q.trim_start_matches('@').split('/').next().unwrap_or(q);
    if q == r || q == r_module || q.is_empty() {
        return true;
    }
    let mut it = q.chars();
    r.chars().next() == q.chars().next() && r.chars().all(|c| it.any(|d| d == c))
}

/// Whether every occurrence of the tail `tail` of the qualified literal `lit` in `text` belongs to another module than
/// the literal's qualifier: `torch.from_dlpack(…)` for `numpy.from_dlpack` (`torch` imported as a module), or a bare
/// `from_dlpack` that `text` imports from `torch.utils.dlpack`. An owner the code cannot place (a variable, a name
/// imported from nowhere) keeps the occurrence.
fn foreign_tail(text: &str, lit: &str, tail: &str, aliases: &mut Option<HashMap<String, String>>) -> bool {
    let aliases = aliases.get_or_insert_with(|| module_aliases(text));
    let r = lit.split('.').next().unwrap_or("").to_ascii_lowercase();
    let r_module = aliases.get(&r).cloned().unwrap_or_else(|| r.clone());
    let is = |q: &str| qualifier_is(&r, &r_module, q);
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$';
    let imported = import_source(text, tail).filter(|m| !m.starts_with('.'));
    let bare_foreign = imported.as_deref().is_some_and(|m| !is(&m.split(['.', '/']).next().unwrap_or(m).to_ascii_lowercase()) && !is(&m.to_ascii_lowercase()));
    let mut any = false;
    for (i, _) in text.match_indices(tail) {
        if text[..i].chars().next_back().is_some_and(word) || text[i + tail.len()..].chars().next().is_some_and(word) {
            continue;
        }
        any = true;
        let before = &text[..i];
        let foreign = if let Some(recv) = before.strip_suffix('.') {
            let chain: String = recv.chars().rev().take_while(|c| word(*c) || *c == '.').collect::<Vec<_>>().into_iter().rev().collect();
            let q0 = chain.split('.').next().unwrap_or("").to_ascii_lowercase();
            aliases.get(&q0).is_some_and(|m| !is(m) && !is(&q0))
        } else {
            bare_foreign
        };
        if !foreign {
            return false;
        }
    }
    any
}

const ANY: u8 = 1;
const TOKEN: u8 = 2; // bounded by characters outside [\w$]
const WHOLE: u8 = 4; // bounded by characters outside [\w-] (the applied check)

/// Hits of a set of literals in the repository.
#[derive(Debug, Default)]
pub struct Hits {
    /// literal → files it was found in, application files first (by `Role`, then path).
    pub usage: HashMap<String, Vec<String>>,
    /// literal → files where it is a whole token (`[\w-]` boundaries) or the file's name.
    pub whole: HashMap<String, Vec<String>>,
    /// literal → the same files as `usage`, in its order, as indices into `Repo::paths`: per-technology work over
    /// millions of hits indexes rather than hashes paths.
    pub ix: HashMap<String, Vec<u32>>,
    /// Qualified literal → files (indices into `Repo::paths`) it matched only by a plain-word tail (`test.describe` as
    /// `describe`, not the whole literal). Such a hit orders the queue but is never shown as evidence (`Scope`).
    pub tail_only: HashMap<String, HashSet<u32>>,
    /// Qualified literal → files it matched only by its tail, plain word or not (`test.beforeAll` as `beforeAll`): left
    /// out of `Scope::exact_evidence`, and elsewhere shown only under the identifier rule.
    pub by_tail: HashMap<String, HashSet<u32>>,
    /// CLI-flag literal (`cli_flag`) → file (index into `Repo::paths`) → the command words (`find_with_commands`'
    /// `commands`) on the lines holding it; `*` when one occurrence is a CSS custom property (a stylesheet,
    /// `var(--x`, `--x:`). The funnel keeps a flag's hit only where a word runs its technology (`flag_filtered`).
    pub flag_lines: HashMap<String, HashMap<u32, BTreeSet<String>>>,
}

fn rust_naming_literal(lit: &str) -> bool {
    lit.ends_with("::") || rust_use_literal(lit)
}

/// A Cargo naming hit must be Rust code, and an import spelling must begin a use item.
/// `spans`: the file's comment and string spans (`lex_spans`), read once per file.
fn rust_naming_hit(text: &str, spans: &(Vec<(usize, usize)>, Vec<StringSpan>), at: usize, lit: &str) -> bool {
    let (comments, strings) = spans;
    if comments.iter().any(|(s, e)| *s <= at && at < *e) || strings.iter().any(|(s, e, _)| *s <= at && at < *e) {
        return false;
    }
    if !rust_use_literal(lit) {
        // A path names the crate at its head (`serde::`, `::serde::`), not as another identifier's tail (`myserde::`)
        // or a module further along one (`config::serde::`).
        let ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
        let before = &text.as_bytes()[..at];
        return match before.last() {
            Some(&c) if ident(c) => false,
            Some(b':') => before.ends_with(b"::") && !before[..before.len() - 2].last().is_some_and(|&c| ident(c) || c == b'>'),
            _ => true,
        };
    }
    let start = text[..at].rfind('\n').map_or(0, |i| i + 1);
    let prefix = text[start..at].trim();
    if prefix.is_empty() || prefix.ends_with('{') { return true; }
    if prefix == "pub" || prefix.starts_with("pub(") && prefix.ends_with(')') { return true; }
    false
}

/// Whether the JavaScript-family text at `at` is inside a line comment, a block-comment line (`* …`) or a string opened
/// earlier on the same line (an odd number of unescaped quotes of one kind before it).
fn quoted_or_commented(text: &str, at: usize) -> bool {
    let line = &text[text[..at].rfind('\n').map_or(0, |i| i + 1)..at];
    let lead = line.trim_start();
    if lead.starts_with("//") || lead.starts_with('*') || lead.starts_with("/*") || line.contains("//") && !line.contains("://") {
        return true;
    }
    let b = line.as_bytes();
    b"\"'`".iter().any(|q| (0..b.len()).filter(|&i| b[i] == *q && (i == 0 || b[i - 1] != b'\\')).count() % 2 == 1)
}

/// Mark in `Hits::flag_lines` for an occurrence that is a CSS custom property.
pub const CSS_PROPERTY: &str = "*";


impl Hits {
    pub fn used(&self, lit: &str) -> bool {
        self.usage.get(lit).is_some_and(|f| !f.is_empty())
    }
}

/// Match `usage_lits` (the ordering rule: a word literal as a token, anything else as a substring, or its tail
/// as a token) and `whole_lits` (whole tokens or file names only).
pub fn find(repo: &Repo, usage_lits: &BTreeSet<String>, whole_lits: &BTreeSet<String>) -> Hits {
    find_with_commands(repo, usage_lits, whole_lits, &BTreeSet::new())
}

/// `find`, also noting for each CLI-flag literal which of `commands` (lowercase words that run a technology,
/// `command_words`) share a command line with it (`Hits::flag_lines`). Empty `commands`: no flag is noted.
pub fn find_with_commands(repo: &Repo, usage_lits: &BTreeSet<String>, whole_lits: &BTreeSet<String>, commands: &BTreeSet<String>) -> Hits {
    let mut patterns: Vec<String> = vec![];
    let mut idx: BTreeMap<String, usize> = BTreeMap::new();
    let mut add = |p: &str, patterns: &mut Vec<String>| {
        if !idx.contains_key(p) {
            idx.insert(p.to_string(), patterns.len());
            patterns.push(p.to_string());
        }
    };
    for l in usage_lits {
        add(l, &mut patterns);
        if let Some(t) = tail_of(l) {
            add(&t, &mut patterns);
        }
    }
    for l in whole_lits {
        add(l, &mut patterns);
    }
    let mut hits = Hits::default();
    if patterns.is_empty() {
        return hits;
    }
    let ac = AhoCorasick::builder().match_kind(MatchKind::Standard).build(&patterns).expect("literal automaton");
    let word = |c: Option<u8>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80);
    let wordish = |c: Option<u8>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-' || c >= 0x80);
    // Resolved once: each literal's pattern (and its tail's), and per pattern the literals it can satisfy, so a file
    // only evaluates the literals whose patterns occur in it.
    let usage_ix: Vec<(&String, usize, Option<usize>, bool)> =
        usage_lits.iter().map(|l| (l, idx[l], tail_of(l).and_then(|t| idx.get(&t).copied()), is_word(l))).collect();
    // Literals whose tail is a plain word: a hit by the tail alone is recorded as such.
    let plain_tail: Vec<bool> = usage_ix.iter().map(|(_, _, t, _)| t.is_some_and(|t| plain_word(&patterns[t]))).collect();
    let qualified: Vec<bool> = usage_ix.iter().map(|(l, ..)| qualified_name(l)).collect();
    let whole_ix: Vec<(&String, usize)> = whole_lits.iter().map(|l| (l, idx[l])).collect();
    let mut usage_by_pat: Vec<Vec<usize>> = vec![vec![]; patterns.len()];
    for (i, (_, p, t, _)) in usage_ix.iter().enumerate() {
        usage_by_pat[*p].push(i);
        if let Some(t) = t {
            usage_by_pat[*t].push(i);
        }
    }
    let mut whole_by_pat: Vec<Vec<usize>> = vec![vec![]; patterns.len()];
    for (i, (_, p)) in whole_ix.iter().enumerate() {
        whole_by_pat[*p].push(i);
    }
    // Per file, the usage and whole literals it holds; files are matched on every core and merged in file order.
    let is_flag: Vec<bool> = patterns.iter().map(|p| cli_flag(p)).collect();
    let flag_pat: Vec<bool> = is_flag.iter().map(|f| *f && !commands.is_empty()).collect();
    let module_pat: Vec<bool> = patterns.iter().map(|p| module_naming(p)).collect();
    let per_file = par_map(&repo.files, |(path, text)| {
        let b = text.as_bytes();
        let js = js_code(path);
        let mut bits: HashMap<usize, u8> = HashMap::new();
        let style = path.rsplit_once('.').is_some_and(|(_, x)| STYLE_EXT.contains(&x.to_ascii_lowercase().as_str()));
        let mut flags: Vec<(usize, BTreeSet<String>)> = vec![];
        let rust_spans = std::cell::OnceCell::new();
        for m in ac.find_overlapping_iter(text) {
            let p = m.pattern().as_usize();
            // A flag is a whole word: `--run` is not in `--runner`, `--runInBand`, `var(--run-data--color)` or `--custom--run`.
            if is_flag[p] && (wordish(m.start().checked_sub(1).map(|i| b[i])) || wordish(b.get(m.end()).copied())) {
                continue;
            }
            if flag_pat[p] {
                let css = style || text[..m.start()].ends_with("var(") || b.get(m.end()) == Some(&b':');
                let words: BTreeSet<String> = if css {
                    [CSS_PROPERTY.to_string()].into()
                } else {
                    line_words(text, m.start()).filter(|w| commands.contains(w)).collect()
                };
                match flags.iter_mut().find(|(q, _)| *q == p) {
                    Some((_, ws)) => ws.extend(words),
                    None => flags.push((p, words)),
                }
            }
            // An import written in a comment or a string (an error message telling the user to `import WebSocket from
            // 'ws'`) does not import the package: such a file is not about it (`Scope`).
            if js && module_pat[p] && quoted_or_commented(text, m.start()) {
                continue;
            }
            if path.ends_with(".rs") && rust_naming_literal(&patterns[p]) && !rust_naming_hit(text, rust_spans.get_or_init(|| lex_spans("source.rs", text)), m.start(), &patterns[p]) {
                continue;
            }
            let before = if m.start() == 0 { None } else { Some(b[m.start() - 1]) };
            let after = b.get(m.end()).copied();
            let pat = patterns[p].as_bytes();
            let (first, last) = (Some(pat[0]), Some(pat[pat.len() - 1]));
            let mut v = ANY;
            // Only check a boundary where the literal itself starts/ends with a word character.
            if (!word(first) || !word(before)) && (!word(last) || !word(after)) {
                v |= TOKEN;
            }
            if (!wordish(first) || !wordish(before)) && (!wordish(last) || !wordish(after)) {
                v |= WHOLE;
            }
            *bits.entry(p).or_default() |= v;
        }
        // A relative path in a manifest's own layout (`"exports": {"./src/*": …}`) is the repository's package, not a
        // dependency's: such a literal counts there only when it also occurs outside those fields.
        // Its tail (`client` of `./src/setup.client`) does not stand in for it there either.
        let mut own_layout: HashSet<usize> = HashSet::new();
        if path.rsplit('/').next() == Some("package.json") && bits.keys().any(|p| relative_path(&patterns[*p])) {
            let rest = without_own_layout(text);
            own_layout = bits
                .keys()
                .copied()
                .filter(|p| relative_path(&patterns[*p]) && rest.as_ref().is_some_and(|r| !r.contains(patterns[*p].as_str())))
                .collect();
            bits.retain(|p, _| !own_layout.contains(p));
        }
        let (mut usage, mut whole, mut tail): (Vec<usize>, Vec<usize>, Vec<(usize, bool)>) = (vec![], vec![], vec![]);
        if bits.is_empty() {
            return (usage, whole, tail, flags);
        }
        let has = |p: usize, bit: u8| bits.get(&p).is_some_and(|v| v & bit != 0);
        let mut aliases: Option<HashMap<String, String>> = None;
        let mut cand: Vec<usize> = bits.keys().flat_map(|p| usage_by_pat[*p].iter().copied()).collect();
        cand.sort_unstable();
        cand.dedup();
        for i in cand {
            let (_, p, t, word_lit) = usage_ix[i];
            if own_layout.contains(&p) {
                continue;
            }
            // A qualified name is whole too: `np.from_dlpack` is not in `jnp.from_dlpack`.
            let full = if word_lit || qualified[i] { has(p, TOKEN) } else { has(p, ANY) };
            let by_tail = !word_lit
                && !full
                && t.is_some_and(|t| has(t, TOKEN) && !(qualified[i] && foreign_tail(text, usage_ix[i].0, &patterns[t], &mut aliases)));
            if full || by_tail {
                usage.push(i);
            }
            if by_tail {
                tail.push((i, plain_tail[i]));
            }
        }
        for i in bits.keys().flat_map(|p| whole_by_pat[*p].iter().copied()) {
            if has(whole_ix[i].1, WHOLE) {
                whole.push(i);
            }
        }
        (usage, whole, tail, flags)
    });
    // Hit files by index into `repo.files` (sorted by path) until the end: a large repository has millions of
    // literal × file hits.
    let at: HashMap<&str, u32> = repo.paths.iter().enumerate().map(|(i, p)| (p.as_str(), i as u32)).collect();
    let path_ix: Vec<u32> = repo.files.iter().map(|(p, _)| at.get(p.as_str()).copied().unwrap_or(u32::MAX)).collect();
    let mut usage_files: Vec<Vec<usize>> = vec![vec![]; usage_ix.len()];
    for (f, (usage, whole, tail, flags)) in per_file.into_iter().enumerate() {
        for (p, words) in flags {
            hits.flag_lines.entry(patterns[p].clone()).or_default().entry(path_ix[f]).or_default().extend(words);
        }
        for i in usage {
            usage_files[i].push(f);
        }
        for (i, plain) in tail {
            if plain {
                hits.tail_only.entry(usage_ix[i].0.clone()).or_default().insert(path_ix[f]);
            }
            hits.by_tail.entry(usage_ix[i].0.clone()).or_default().insert(path_ix[f]);
        }
        for i in whole {
            hits.whole.entry(whole_ix[i].0.clone()).or_default().push(repo.files[f].0.clone());
        }
    }
    // Application files first, so the evidence a reader sees (the first few) is production use when there is any;
    // then by path. A file's role is computed once, however many literals it holds.
    let mut roles: Vec<Option<Role>> = vec![None; repo.files.len()];
    let mut by_path: Vec<usize> = (0..repo.files.len()).collect();
    by_path.sort_unstable_by(|a, b| repo.files[*a].0.cmp(&repo.files[*b].0));
    let mut rank = vec![0; repo.files.len()];
    for (r, f) in by_path.into_iter().enumerate() {
        rank[f] = r;
    }
    for (i, files) in usage_files.into_iter().enumerate() {
        let l = usage_ix[i].0;
        let mut ranked: Vec<(Role, usize, &str, u32)> = files
            .into_iter()
            .map(|f| (*roles[f].get_or_insert_with(|| repo.role(&repo.files[f].0)), rank[f], repo.files[f].0.as_str(), path_ix[f]))
            .collect();
        ranked.sort_unstable();
        // A file-name literal (`middleware.ts`, `prisma/schema.prisma`) also matches a file of that name.
        if l.contains('.') && !l.contains(char::is_whitespace) && repo.names.contains(l) {
            let suffix = format!("/{l}");
            let mut named: Vec<(Role, &str, u32)> = ranked.iter().map(|(r, _, p, x)| (*r, *p, *x)).collect();
            named.extend(
                repo.paths.iter().enumerate().filter(|(_, p)| *p == l || p.ends_with(&suffix)).map(|(x, p)| (repo.role(p), p.as_str(), x as u32)),
            );
            named.sort_unstable();
            named.dedup();
            ranked = named.into_iter().map(|(r, p, x)| (r, 0, p, x)).collect();
        }
        if !ranked.is_empty() {
            hits.ix.insert(l.clone(), ranked.iter().map(|(.., x)| *x).collect());
            hits.usage.insert(l.clone(), ranked.into_iter().map(|(_, _, p, _)| p.to_string()).collect());
        }
    }
    for l in whole_lits {
        let suffix = format!("/{l}");
        if repo.names.contains(l) {
            for p in repo.paths.iter().filter(|p| *p == l || p.ends_with(&suffix)) {
                hits.whole.entry(l.clone()).or_default().push(p.clone());
            }
        }
    }
    hits
}

/// The central term-rarity sample: for each term, how many of the sample repositories contain it, by exactly the rule
/// the funnel ranks with (`find`'s usage match on the term as `clean_lit` cleans it). A term `clean_lit` drops counts
/// 0; the edge never matches it either.
pub fn sample_counts(repos: &[Repo], terms: &[String]) -> BTreeMap<String, u32> {
    let lits: BTreeMap<&String, String> = terms.iter().filter_map(|t| clean_lit(t).map(|l| (t, l))).collect();
    let set: BTreeSet<String> = lits.values().cloned().collect();
    let hits: Vec<Hits> = repos.iter().map(|r| find(r, &set, &BTreeSet::new())).collect();
    terms.iter().map(|t| (t.clone(), lits.get(t).map_or(0, |l| hits.iter().filter(|h| h.used(l)).count() as u32))).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_parameter_or_local_of_the_file_is_not_the_librarys_property() {
        // The repository's own parameter, typed or not, over several lines too (playwright's `lineNumber`).
        assert!(own_binding("a.ts", "async f(\n  cell: number,\n  lineNumber: number\n): Promise<boolean> {\n  if (lineNumber < 1) {}\n  return g(cell, lineNumber);\n}", "lineNumber"));
        assert!(own_binding("a.ts", "async clickCodeGutter(lineNumber: number): Promise<boolean> {\n  return lineNumber;\n}", "lineNumber"));
        assert!(own_binding("a.svelte", "<script>\nconst baseUrl = window.location.origin;\nopen(baseUrl);\n</script>", "baseUrl"));
        // The library's property, read or passed, beside a binding of that name or not.
        assert!(!own_binding("a.ts", "const lineNumber = loc.lineNumber;", "lineNumber"));
        assert!(!own_binding("a.ts", "const onFinish = () => {};\nuseChat({ onFinish });", "onFinish"));
        assert!(!own_binding("a.ts", "f({ lineNumber: 1 });", "lineNumber"));
        // A destructured parameter binds the library's object; a condition or a call declares nothing.
        assert!(!own_binding("a.ts", "test(({ lineNumber }) => { use(lineNumber); });", "lineNumber"));
        assert!(!own_binding("a.ts", "if (lineNumber) { f(lineNumber); }", "lineNumber"));
        // A default before it does not hide a parameter; a bracket in a string opens nothing.
        assert!(own_binding("a.ts", "function f(o = {}, lineNumber: number) { return lineNumber; }", "lineNumber"));
        assert!(own_binding("a.ts", "function f(s = '(', lineNumber: number) { return lineNumber; }", "lineNumber"));
        assert!(own_binding("a.ts", "const f = lineNumber => lineNumber + 1;", "lineNumber"));
        assert!(own_binding("a.ts", "const f = (...lineNumber: number[]) => lineNumber;", "lineNumber"));
        assert!(!own_binding("a.ts", "const lineNumber = 1;\nconst s = `at ${loc.lineNumber}`;", "lineNumber"));
        // A quoted key names the property; an imported name is the library's.
        assert!(!own_binding("a.ts", "const lineNumber = 1;\nf({ 'lineNumber': lineNumber });", "lineNumber"));
        assert!(!own_binding("a.ts", "import { lineNumber } from 'lib';\nfunction g(lineNumber: number) {}", "lineNumber"));
        // Not JavaScript: left to the language's own rules.
        assert!(!own_binding("a.py", "lineNumber = 1", "lineNumber"));
    }

    #[test]
    fn a_package_is_imported_as_a_whole_specifier() {
        assert!(imports_package("a.ts", "WEBSOCKET = require('ws');", "ws"));
        assert!(imports_package("a.ts", "import { WebSocket } from \"ws\";", "ws"));
        assert!(imports_package("a.ts", "const x = await import('ws/lib/x');", "ws"));
        assert!(!imports_package("a.ts", "import { a } from './ws-connection';\nconst u = 'wsUrl';\nf('ws');", "ws"));
        assert!(!imports_package("a.ts", "// const w = require('ws');\nconst w = 1;", "ws"));
    }

    #[test]
    fn a_python_module_is_imported_by_a_statement_or_by_name() {
        for t in ["import ws\n", "import ws.sub\n", "import ws as w\n", "import os, ws.sub as w\n", "from ws import a\n", "from ws.sub import (\n    a,\n)\n", "def f():\n    import ws\n", "m = importlib.import_module(\"ws.sub\")\n", "try: import ws\nexcept ImportError: pass\n"] {
            assert!(imports_package("a.py", t, "ws"), "{t}");
        }
        for t in ["from . import ws\n", "from .ws import a\n", "from ..ws.x import a\n", "import wsgi\n", "from wsgi.ws import a\n", "# import ws\n", "x = 'ws'\nws(1)\n", "from a import ws\n", "not_import_module(\"ws\")\n", "# import_module(\"ws\")\n"] {
            assert!(!imports_package("a.py", t, "ws"), "{t}");
        }
    }

    use super::*;

    #[test]
    fn only_rust_use_forms_name_a_module_not_javascript_directives() {
        for lit in cargo_naming_lits("pkg:cargo/serde-json", &[]).iter().filter(|l| !l.ends_with("::") || l.starts_with("use ")) {
            assert!(module_naming(lit), "{lit}");
        }
        for directive in ["use cache", "use client", "use strict", "use server"] {
            assert!(!module_naming(directive), "{directive} is a directive, not an import");
            assert!(!rust_naming_literal(directive));
        }
    }

    #[test]
    fn a_keyword_record_needs_the_keyword_passed_to_a_call_of_its_subject() {
        // microsoft/qlib: pandas deprecates `inplace` of `DataFrame.query` and `regex` of `DataFrame.filter`; the repo
        // passes `inplace=True` to `drop`, defines its own `sort_index(self, axis=0, inplace=True)`, and passes
        // `regex=False` to `Series.str.replace`.
        let drop = "import pandas as pd\ndf = pd.DataFrame()\nq = df.query\ndf.drop(df.columns, axis=1, inplace=True)\n";
        assert!(!py_keyword_site(
            "d.py",
            drop,
            "inplace=",
            "DataFrame.query",
            Some("inplace")
        ));
        assert!(
            !py_keyword_site("d.py", drop, "inplace", "DataFrame.query", Some("inplace")),
            "the facet names the keyword"
        );
        let own =
            "class IndexData:\n    def sort_index(self, axis=0, inplace=True):\n        pass\n";
        assert!(!py_keyword_site(
            "i.py",
            own,
            "inplace=",
            "DataFrame.sort_index",
            Some("inplace")
        ));
        let replace = "s = s.str.replace(\"$\", \"-P\", regex=False)\nx = list(filter(None, s))\n";
        assert!(!py_keyword_site(
            "u.py",
            replace,
            "regex=",
            "DataFrame.filter",
            Some("regex")
        ));
        // mem0: elasticsearch deprecates `api_key` as a per-request transport option (subject `options`); the
        // constructor `Elasticsearch(api_key=...)` is not it, nor is reading `config.api_key`.
        let es = "from elasticsearch import Elasticsearch\nclient = Elasticsearch(cloud_id=config.cloud_id, api_key=config.api_key)\nclient.options(request_timeout=3)\n";
        assert!(!py_keyword_site(
            "es.py",
            es,
            "api_key",
            "options",
            Some("api_key")
        ));
        // A call of the subject passing it is a site: over several lines, after a nested call, beside a string with a comma.
        let q = "df = df.query(\n    \"a > 1, b\",  # why\n    engine=f(x, inplace=False),\n    inplace=True,\n)\n";
        assert!(py_keyword_site(
            "q.py",
            q,
            "inplace=",
            "DataFrame.query",
            Some("inplace")
        ));
        assert!(py_keyword_site(
            "f.py",
            "df.filter(regex='^a')\n",
            "regex=",
            "DataFrame.filter",
            Some("regex")
        ));
        // A comment line before the keyword argument.
        assert!(py_keyword_site("c.py", "df.query(\n    \"a\",\n    # why\n    inplace=True,\n)\n", "inplace=", "DataFrame.query", Some("inplace")));
        // A docstring's example is no call; an f-string's interpolated call is.
        let doc = "def f(df):\n    \"\"\"Like df.query(\"a\", inplace=True).\"\"\"\n    return df.query(\"a\")\n";
        assert!(!py_keyword_site("d.py", doc, "inplace=", "DataFrame.query", Some("inplace")));
        assert!(py_keyword_site("d.py", "x = f\"{df.query('a', inplace=True)}\"\n", "inplace=", "DataFrame.query", Some("inplace")));
        // Only inside a nested call, or compared: not passed to the subject.
        assert!(!py_keyword_site(
            "q.py",
            "df.query(f(inplace=True))\n",
            "inplace=",
            "DataFrame.query",
            Some("inplace")
        ));
        assert!(!py_keyword_site(
            "q.py",
            "df.query(inplace == 1)\n",
            "inplace=",
            "DataFrame.query",
            None
        ));
        // Without a keyword facet or a `kw=` literal, a bare name keeps the file-level rule.
        assert!(py_keyword_site(
            "hub.py",
            "from huggingface_hub import HfApi\nHfApi().list_models()\nx.model_name\n",
            "model_name",
            "list_models",
            None
        ));
    }

    #[test]
    fn a_python_keyword_site_needs_its_subject_api_and_a_use_not_a_parameter() {
        // NousResearch/hermes-agent: huggingface_hub's `list_models(model_name=…)` is deprecated; tools/transcription_local.py
        // imports `huggingface_hub.errors` lazily and takes its own `model_name` parameter, but never lists models.
        let local = "def _normalize_local_model(model_name: Optional[str]) -> str:\n    if not model_name:\n        return D\n    return model_name\n\ndef _load():\n    from huggingface_hub.errors import LocalEntryNotFoundError\n";
        assert!(!py_keyword_site("tools/transcription_local.py", local, "model_name", "list_models", None));
        let call = "from huggingface_hub import HfApi\nHfApi().list_models(model_name='bert')\n";
        assert!(py_keyword_site("hub.py", call, "model_name", "list_models", None));
        // A file that only defines a same-named method is not the API's user.
        let own = "class P:\n    def list_models(self, model_name=None):\n        return model_name\n";
        assert!(!py_keyword_site("p.py", own, "model_name", "list_models", None));
        // fastapi removes `FastAPI(**extra)`: a local helper's `**extra` parameter and its dict splat are not it.
        let helper = "from fastapi import APIRouter\n\ndef _failed_load_slice(errors, **extra) -> dict:\n    return {\"failed\": True, **extra}\n";
        assert!(!py_keyword_site("routers/profiles.py", helper, "**extra", "FastAPI", None));
        let app = "from fastapi import FastAPI\napp = FastAPI(title='x', **extra)\n";
        assert!(py_keyword_site("app.py", app, "**extra", "FastAPI", None));
        // Declared only as a parameter (over several lines, or a lambda's): no use at all.
        let declared = "from fastapi import FastAPI\napp = FastAPI()\ndef f(\n    a,\n    **extra,\n):\n    pass\ng = lambda **extra: 1\n";
        assert!(!py_keyword_site("app.py", declared, "**extra", "FastAPI", None));
        // Unchanged: another language, a prose subject, a qualified literal, the subject itself.
        assert!(py_keyword_site("a.ts", "function f(model_name) {}", "model_name", "list_models", None));
        assert!(py_keyword_site("a.py", "x(model_name=1)", "model_name", "hook markers", None));
        assert!(py_keyword_site("a.py", "def f(): pass", "pytest.mark", "hook markers", None));
        assert!(py_keyword_site("a.py", "app = FastAPI()", "FastAPI", "FastAPI", None));
        // The subject only as another definition's parameter is no use of it; brackets in a quoted default and a `def`
        // in a comment or string are text.
        assert!(!py_keyword_site("p.py", "def f(list_models, model_name):\n    return model_name\n", "model_name", "list_models", None));
        assert!(!py_keyword_site("p.py", "def f(sep=\")\", model_name=None):\n    pass\nlist_models()\n", "model_name", "list_models", None));
        assert!(py_keyword_site("p.py", "# def g(\nlist_models(model_name='x')\n", "model_name", "list_models", None));
        assert!(py_keyword_site("p.py", "s = 'def g('\nlist_models(model_name='x')\n", "model_name", "list_models", None));
    }

    #[test]
    fn a_namespace_written_only_as_a_qualifier_is_beside_what_its_decorator_decorates() {
        assert!(only_as_namespace("t.py", "import pytest\n@pytest.mark.asyncio\nasync def t(): pass\n", "pytest.mark"));
        assert!(!only_as_namespace("t.py", "import pytest\nm = pytest.mark\n", "pytest.mark"), "the namespace itself");
        assert!(!only_as_namespace("t.py", "import pytest\n", "pytest.mark"), "no site");
        assert!(!only_as_namespace("t.py", "x = 1\n# pytest.mark.skip\n", "pytest.mark"), "only in a comment");
        let ctx = ["pytest_addoption".to_string(), "pytest_plugins".to_string()];
        assert!(namespace_beside("p.py", "import pytest\n\n@pytest.mark.tryfirst\ndef pytest_addoption(parser):\n    pass\n", "pytest.mark", &ctx));
        let above = "import pytest\n\npytest_plugins = ['x']\n\n\n@pytest.mark.asyncio\nasync def test_a():\n    pass\n";
        assert!(!namespace_beside("t.py", above, "pytest.mark", &ctx), "context above a decorator is not what it decorates");
        // debpalash/VoiceStudio: `pytest_plugins` two lines above `pytestmark = pytest.mark.usefixtures(...)` is another
        // statement; a non-decorator site takes a record literal on its own line.
        let marks = "import pytest\n\npytest_plugins = ['x']\n\npytestmark = pytest.mark.usefixtures('m')\n";
        assert!(!namespace_beside("t.py", marks, "pytest.mark", &ctx), "a nearby statement is not beside a non-decorator site");
        assert!(namespace_beside("t.py", "pytest_addoption = pytest.mark.tryfirst(pytest_addoption)\n", "pytest.mark", &ctx), "the same statement");
        let commented = "import pytest\n\n@pytest.mark.tryfirst\n# runs first\ndef pytest_addoption(parser):\n    pass\n";
        assert!(namespace_beside("p.py", commented, "pytest.mark", &ctx), "a comment between a decorator and its definition");
        let multi = "@pytest.mark.parametrize(\n    'x',\n    [1],\n)\ndef pytest_addoption(x):\n    pass\n";
        assert!(namespace_beside("p.py", multi, "pytest.mark", &ctx), "a multi-line decorator's arguments");
        let arg = "@pytest.mark.parametrize(\n    pytest_plugins,\n)\ndef test_a(x):\n    pass\n";
        assert!(!namespace_beside("t.py", arg, "pytest.mark", &ctx), "a decorator argument is not the definition");
        assert!(!namespace_beside("t.py", "# pytest_plugins\nm = pytest.mark.foo\n", "pytest.mark", &ctx), "context only in a comment");
    }

    #[test]
    fn a_name_in_a_prose_string_is_not_code() {
        // debpalash/VoiceStudio: setuptools' and torch's advisories name `macOS` and `PyTorch`; an error message or user
        // message writing them is no use of an affected API.
        let msg = "M = {\n    'Q': \"Clear the macOS quarantine flag (xattr -cr the app), then reopen.\",\n}\n";
        assert!(!in_code("backend/core/failure.py", msg, "macOS", true));
        let doc = "def f():\n    \"\"\"Isn't supported by this PyTorch build.\n\n    # not a comment\n    \"\"\"\n    return 1\n";
        assert!(!in_code("a.py", doc, "PyTorch", true), "a docstring across lines");
        assert!(in_code("a.py", "x = macOS.check()\n", "macOS", true), "code");
        assert!(in_code("a.py", "cfg['loadPath'] = 1\n", "loadPath", true), "a key in quotes is code");
        assert!(in_code("a.py", "msg = f\"got {PyTorch.version} here\"\n", "PyTorch", true), "an f-string's interpolation is code");
        assert!(in_code("a.ts", "const s = `v ${getLastOfPath(x)} y`", "getLastOfPath", true), "a template literal's interpolation is code");
        assert!(in_code("a.py", "s = 'see PyTorch docs'\n", "PyTorch", false), "a substring search is unchanged");
        assert!(!in_code("a.py", "s = \"prose {PyTorch} text\"\n", "PyTorch", true), "braces in a plain string are prose");
        assert!(in_code("a.svelte", "<p>Don't stop</p>\n<script>x = 'a b'; getLastOfPath(y)</script>", "getLastOfPath", true), "markup apostrophes");
        assert!(in_code("a.py", "x = \"it's\"; y = 'a b' + getLastOfPath(z)\n", "getLastOfPath", true), "code after closed strings");
    }

    #[test]
    fn a_template_interpolation_is_not_an_object_key() {
        // open-webui/open-webui: `const baseUrl = window.location.origin;` and `${baseUrl}/?model=…` are a local
        // variable, not marked's `baseUrl` option.
        let t = "const baseUrl = window.location.origin;\nconst res = await copyToClipboard(`${baseUrl}/?model=${id}`);\n";
        assert!(!live_site_near("a.svelte", t, "baseUrl", &[], None, true));
        assert!(live_site_near("a.ts", "marked.use({ baseUrl })", "baseUrl", &[], None, true), "shorthand in an object");
    }


    #[test]
    fn a_site_needs_the_records_api_not_a_same_named_one() {
        let installed = |m: &str| ["pydantic", "@ai-sdk/react", "ai"].iter().any(|x| m == *x || m.starts_with(&format!("{x}/")));
        // The file's own classmethod is not pydantic's.
        let own = "from pydantic import ValidationError\n@strawberry.type\nclass P:\n    @classmethod\n    def from_orm(cls, x):\n        return cls()\n\ny = P.from_orm(z)\n";
        assert!(defines(own, "from_orm") && !defines("m = Model.from_orm(z)\n", "from_orm") && !defines("define from_orm", "from_orm"));
        // A method or handler the file keys by the name (a Babel visitor) is its own; a call or type use is not a definition.
        let visitor = "export default {\n  visitor: {\n    CallExpression(path, ctx) {\n      f(path)\n    },\n    async Program(\n      path,\n    ): void {\n    },\n    Identifier: (p) => p,\n  },\n}\n";
        assert!(defines(visitor, "CallExpression") && defines(visitor, "Program") && defines(visitor, "Identifier"));
        assert!(!defines("  addImport(macroImports, state, \"Trans\")\n", "addImport") && !defines("const x = node as CallExpression\n", "CallExpression"));
        assert!(defines("  function addImport(\n    a,\n  ) {\n", "addImport") && !defines("  if (ok) {\n", "ok"));
        // A flag's value counts on a command line that runs the technology, not elsewhere.
        let words = vec!["eslint".to_string()];
        assert!(on_command_line("\"lint\": \"eslint ./packages --flag v10_config_lookup_from_file\",\n", "v10_config_lookup_from_file", &words));
        assert!(!on_command_line("const v10_config_lookup_from_file = 1\n", "v10_config_lookup_from_file", &words));
        // TypeAdapter is not BaseModel, built inline or held in a variable.
        let base = vec!["BaseModel".to_string()];
        let ta = "from pydantic import TypeAdapter\nschema = TypeAdapter(list[int]).json_schema()\n";
        assert!(!scoped_site(ta, "json_schema", &base, &installed));
        let held = "from pydantic import (\n    BaseModel,\n    TypeAdapter,\n)\nadapter = TypeAdapter(X)\ns = adapter.json_schema(mode=m)\n";
        assert!(!scoped_site(held, "json_schema", &base, &installed));
        let typed = "from pydantic import TypeAdapter\nfrom pydantic.json_schema import Mode\ndef f(adapter: TypeAdapter[X]):\n    return adapter.json_schema()\n";
        assert!(!scoped_site(typed, "json_schema", &base, &installed));
        // A model of the repository's own, or a receiver the code cannot place, keeps the site.
        assert!(scoped_site("from .models import User\nUser.json_schema()\n", "json_schema", &base, &installed));
        assert!(scoped_site("from .models import User\nUser(a=1).json_schema()\n", "json_schema", &base, &installed));
        assert!(scoped_site("def f(m):\n    return m.json_schema()\n", "json_schema", &base, &installed));
        // An option of another package's constructor is not the AI SDK's call option; the named call's is.
        let ctx: Vec<String> = ["generateText", "streamText", "Agent", "ToolLoopAgent"].iter().map(|s| s.to_string()).collect();
        let chat = "import { Chat } from \"@ai-sdk/react\";\nimport { DefaultChatTransport } from \"ai\";\nconst chat = new Chat<M>({\n  transport,\n  onFinish: ({ messages }) => {\n    done(messages);\n  },\n});\n";
        assert!(!scoped_site(chat, "onFinish", &ctx, &installed));
        let st = "import { streamText } from 'ai';\nconst r = streamText({ model, onFinish: () => {} });\n";
        assert!(scoped_site(st, "onFinish", &ctx, &installed));
        assert!(scoped_site(&format!("{chat}\n{st}"), "onFinish", &ctx, &installed), "one site of the record's API is enough");
        // A plain call says nothing about its receiver.
        assert!(scoped_site("import { expect } from 'vitest';\nexpect(f).toBeCalled();\n", "toBeCalled", &ctx, &installed));
        assert_eq!(import_source("from pydantic import BaseModel, TypeAdapter as TA\n", "TA").as_deref(), Some("pydantic"));
        assert_eq!(import_source("import { a, Chat } from '@ai-sdk/react';", "Chat").as_deref(), Some("@ai-sdk/react"));
        assert_eq!(import_source("import { Chat } from './chat';", "Chat").as_deref(), Some("./chat"));
    }
    #[test]
    fn a_call_is_the_identifier_then_a_parenthesis_not_a_declaration_or_a_name() {
        assert!(called("schema = Model.json_schema()", "json_schema"));
        assert!(called("x = json_schema (m)", "json_schema"));
        assert!(!called("args_schema=json_schema_to_model(json_schema=params)", "json_schema"), "a keyword and a longer helper");
        assert!(!called("from composio.utils.json_schema import dereference_json_schema\ndereference_json_schema(s)", "json_schema"));
        assert!(!called("def json_schema(self):", "json_schema"), "its own definition");
        assert!(!called("function json_schema() {}", "json_schema"));
    }

    #[test]
    fn a_signature_with_parameters_has_an_arity_and_only_calls_of_it_match() {
        assert_eq!(call_arity("cy.stub(object, name, fn)"), Some((3, Some(3))));
        assert_eq!(call_arity("`useQuery(key, fn, options?)`"), Some((2, Some(3))));
        assert_eq!(call_arity("fs.rmdir(path[, options], callback)"), Some((2, Some(3))));
        assert_eq!(call_arity("app.listen([port])"), Some((0, Some(1))));
        assert_eq!(call_arity("f(a: string[], b?: number)"), Some((1, Some(2))));
        assert_eq!(call_arity("on(evt, (e) => e)"), Some((2, Some(2))));
        assert_eq!(call_arity("require('stylelint')"), Some((1, Some(1))));
        assert_eq!(call_arity("update_current_trace(public=True)"), None, "a keyword argument");
        assert_eq!(call_arity("require(\"url\").parse()"), None);
        assert_eq!(call_arity(":has(.survey-question:empty)"), None);
        assert_eq!(call_arity("log(fmt, ...args)"), Some((1, None)));
        assert_eq!(call_arity("json_schema()"), None, "a call without parameters names the API");
        assert_eq!(call_arity("f(...)"), None);
        assert_eq!(call_arity("cy.stub"), None);
        let three = (3, Some(3));
        assert!(!called_with("connect: cy.stub(),\nx: cy.stub().returns(n)", "cy.stub", three), "no arguments");
        assert!(!called_with("cy.stub(win, 'open')", "cy.stub", three), "two arguments");
        assert!(called_with("cy.stub(win, 'open', () => { f(a, b) })", "cy.stub", three));
        assert!(called_with("cy.stub(\n  win,\n  'a,b',\n  fn,\n)", "cy.stub", three), "a trailing comma and a comma in a string");
        assert!(called_with("cy.stub(...args)", "cy.stub", three), "a spread cannot be counted");
        assert!(!called_with("function cy.stub(a, b, c) {}", "cy.stub", three));
    }

    fn repo(files: &[(&str, &str)]) -> Repo {
        let mut r = Repo::default();
        for (p, t) in files {
            r.files.push((p.to_string(), t.to_string()));
            r.names.insert(p.to_string());
            r.names.insert(p.rsplit('/').next().unwrap().to_string());
            r.paths.push(p.to_string());
        }
        r.files.sort_by(|a, b| a.0.cmp(&b.0));
        r
    }
    fn set(x: &[&str]) -> BTreeSet<String> {
        x.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_cargo_alias_names_the_crate_only_in_the_package_that_declares_it() {
        let r = repo(&[
            ("app/src/main.rs", "use json::Value;\n"),
            ("other/src/lib.rs", "use json::Value;\n"),
            ("other/src/direct.rs", "use serde_json::Value;\n"),
            ("app/README.md", "use json::Value;\n"),
            ("app/src/lifetimes.rs", "fn f<'a>(v: &'a serde_json::Value, c: char) -> &'a str { let _ = 'x'; let _ = '\\''; v.as_str().unwrap() }\n"),
        ]);
        let purl = "pkg:cargo/serde-json".to_string();
        let h = find(&r, &cargo_naming_lits(&purl, &["json".into()]).into_iter().collect(), &set(&[]));
        let aliases = BTreeMap::from([(purl.clone(), CargoAliases::from([("json".to_string(), BTreeSet::from(["app".to_string()]))]))]);
        let root = ["."];
        let purls = vec![purl.clone()];
        let s = Scope::new("cargo", &root, &purls, &[], &h, &r.paths).with_cargo_aliases(&purls, &aliases);
        assert!(s.importing.contains("app/src/main.rs"), "the declaring package's alias import");
        assert!(!s.importing.contains("other/src/lib.rs"), "another package's `json` is its own module");
        assert!(s.importing.contains("other/src/direct.rs"), "the crate's own name counts everywhere");
        assert!(!s.importing.contains("app/README.md"), "an alias names the crate in Rust source only");
        assert_eq!(h.usage.get("serde_json::").unwrap(), &["app/src/lifetimes.rs", "other/src/direct.rs"], "a lifetime opens no string");
    }

    #[test]
    fn cargo_imports_are_rust_syntax_only_and_support_package_aliases() {
        let r = repo(&[
            ("src/conventional.rs", "use serde_json::Value;\n"),
            ("src/root.rs", "use serde_json;\nuse serde_json as json;\n"),
            ("src/alias.rs", "pub use local_json::Value;\n"),
            ("src/extern.rs", "extern crate serde_json;\n"),
            ("src/extern_as.rs", "extern crate serde_json as json;\n"),
            ("src/absolute.rs", "let v = ::serde_json::json!({});\n"),
            ("src/tail.rs", "let v = myserde_json::from_str(x);\nlet w = config::serde_json::load();\n"),
            ("src/path.rs", "let value = serde_json::from_str(input)?;\n"),
            ("src/comment.rs", "// use serde_json::Value;\n/* extern crate serde_json; */\n/* outer /* nested */\nuse serde_json::Value; */\n"),
            ("src/string.rs", r#"const MESSAGE: &str = "use serde_json::Value;";"#),
            ("src/unrelated.rs", r#"let text = "serde_json";"#),
            ("src/raw.rs", r###"let text = r##"docs:
use serde_json::Value;
"##;
"###),
        ]);
        let purl = "pkg:cargo/serde-json".to_string();
        let lits = cargo_naming_lits(&purl, &["local-json".into()]);
        let h = find(&r, &lits.into_iter().collect(), &set(&[]));
        assert_eq!(h.usage.get("use serde_json::").unwrap(), &["src/conventional.rs"]);
        assert_eq!(h.usage.get("extern crate serde_json;").unwrap(), &["src/extern.rs"]);
        assert_eq!(h.usage.get("extern crate serde_json as ").unwrap(), &["src/extern_as.rs"]);
        assert!(module_naming("extern crate serde_json as "));
        assert_eq!(h.usage.get("use serde_json;").unwrap(), &["src/root.rs"]);
        assert_eq!(h.usage.get("use serde_json as ").unwrap(), &["src/root.rs"]);
        assert_eq!(h.usage.get("use local_json::").unwrap(), &["src/alias.rs"]);
        assert_eq!(h.usage.get("serde_json::").unwrap(), &["src/absolute.rs", "src/conventional.rs", "src/path.rs"], "a path's head, not another identifier's tail or a module along a path");
        assert!(own_code("src/lib.rs", "cargo"));
        assert!(foreign_code("src/lib.rs", "npm"));
    }

    #[test]
    fn a_qualified_tail_of_another_module_is_not_a_hit() {
        // kornia: `numpy.from_dlpack` is not `torch.from_dlpack(...)` nor `from torch.utils.dlpack import from_dlpack`.
        let r = repo(&[
            ("a.py", "import torch\nfrom kornia.core.external import numpy as _np\nx = torch.from_dlpack(m)\n"),
            ("b.py", "from torch.utils.dlpack import from_dlpack\ny = from_dlpack(c)\n"),
            ("c.py", "from numpy import from_dlpack\ny = from_dlpack(c)\n"),
            ("d.py", "import numpy as np\ny = np.from_dlpack(c)\n"),
            ("e.py", "y = arr.from_dlpack(c)\n"),
            ("f.py", "import jax.numpy as jnp\ny = jnp.from_dlpack(c)\n"),
        ]);
        let h = find(&r, &set(&["numpy.from_dlpack", "np.from_dlpack"]), &set(&[]));
        let files = |l: &str| h.usage.get(l).cloned().unwrap_or_default();
        assert_eq!(files("numpy.from_dlpack"), vec!["c.py", "d.py", "e.py"], "own module, its alias, an unplaced receiver");
        assert_eq!(files("np.from_dlpack"), vec!["c.py", "d.py", "e.py"], "`np` abbreviates numpy");
        assert!(foreign_tail("import { describe } from 'vitest'\ndescribe('x')", "test.describe", "describe", &mut None));
        assert!(!foreign_tail("import * as z from 'zod'\nz.object({})", "z.object", "object", &mut None));
    }

    #[test]
    fn a_data_file_under_tests_is_a_fixture() {
        assert!(data_fixture("unittests/scans/api_blackduck/many_vulns.json"));
        assert!(data_fixture("tests/fixtures/report.yaml"));
        assert!(!data_fixture("unittests/test_x.py"), "test code");
        assert!(!data_fixture("dojo/settings.json"), "application data");
    }

    #[test]
    fn cli_flags_are_whole_words_and_note_the_command_line() {
        let r = repo(&[
            ("package.json", "{\"bench\": \"vitest bench --run\",\n\"x\": \"node s.mjs --runner direct\"}"),
            ("a.vue", "<style>.a { color: var(--run-data--color) }</style>"),
            ("b.css", ".b { --run: 1 }"),
            ("c.json", "{\"x\": \"vitest --custom--run\"}"),
        ]);
        let h = find_with_commands(&r, &set(&["--run"]), &set(&[]), &set(&["vitest", "node"]));
        assert_eq!(h.usage["--run"], vec!["b.css".to_string(), "package.json".to_string()], "not `--runner` nor `--run-data`");
        let words = &h.flag_lines["--run"];
        assert_eq!(words[&0], set(&["vitest"]), "package.json: the words of the line holding it");
        assert_eq!(words[&2], set(&[CSS_PROPERTY]));
        assert!(cli_flag("--scope") && cli_flag("--import tsx") && !cli_flag("-webkit-mask") && !cli_flag("--") && !cli_flag("---"));
        assert_eq!(command_words("pkg:npm/%40playwright/test"), vec!["playwright"], "`test` is any script's name");
        assert_eq!(command_words("pkg:npm/%40biomejs/biome"), vec!["biomejs", "biome"]);
        assert_eq!(command_words("pkg:npm/webpack-cli"), vec!["webpack-cli", "webpack"]);
    }

    #[test]
    fn cleaning() {
        assert_eq!(clean_lit("`setConnection(`").as_deref(), Some("setConnection"));
        assert_eq!(clean_lit("revalidateTag()").as_deref(), Some("revalidateTag"));
        assert_eq!(clean_lit("'next/image'").as_deref(), Some("next/image"));
        assert_eq!(clean_lit("node:sqlite/2").as_deref(), Some("node:sqlite"));
        assert_eq!(clean_lit("abc"), None);
    }

    #[test]
    fn word_literals_match_whole_tokens_only() {
        let r = repo(&[("a.ts", "const cacheLifeX = 1; useCache()"), ("b.ts", "import { cacheLife } from 'next/cache'")]);
        let h = find(&r, &set(&["cacheLife", "useCache", "next/cache"]), &set(&[]));
        assert_eq!(h.usage["cacheLife"], vec!["b.ts".to_string()], "cacheLifeX is not cacheLife");
        assert!(h.used("useCache"));
        assert_eq!(h.usage["next/cache"], vec!["b.ts".to_string()]);
    }

    #[test]
    fn dotted_literal_matches_by_substring_or_long_tail_token() {
        let r = repo(&[("next.config.ts", "export default { images: { minimumCacheTTL: 60 } }")]);
        let h = find(&r, &set(&["images.minimumCacheTTL", "experimental.ppr"]), &set(&[]));
        assert!(h.used("images.minimumCacheTTL"), "tail token minimumCacheTTL");
        assert!(!h.used("experimental.ppr"), "tail `ppr` is too short");
    }

    #[test]
    fn whole_token_applied_check_and_file_names() {
        let r = repo(&[("src/proxy.ts", "export function proxy() {}\nconst x = updateTagged;"), ("a.ts", "foo-updateTag")]);
        let h = find(&r, &set(&[]), &set(&["updateTag", "proxy.ts", "middleware.ts", "proxy"]));
        assert!(!h.whole.contains_key("updateTag"), "updateTagged and foo-updateTag are not whole tokens");
        assert!(h.whole.contains_key("proxy.ts"), "a file name counts");
        assert!(!h.whole.contains_key("middleware.ts"));
        assert!(h.whole.contains_key("proxy"));
    }

    #[test]
    fn file_name_literals_match_files() {
        let r = repo(&[("prisma/schema.prisma", "model User {}"), ("src/middleware.ts", "export {}")]);
        let h = find(&r, &set(&["schema.prisma", "middleware.ts", "proxy.ts"]), &set(&[]));
        assert_eq!(h.usage["schema.prisma"], vec!["prisma/schema.prisma".to_string()]);
        assert_eq!(h.usage["middleware.ts"], vec!["src/middleware.ts".to_string()]);
        assert!(!h.used("proxy.ts"));
    }

    #[test]
    fn collect_respects_gitignore_and_skips_node_modules_and_lockfiles() {
        let d = tempfile::tempdir().unwrap();
        let w = |p: &str, t: &str| {
            let p = d.path().join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, t).unwrap();
        };
        w(".gitignore", "secret/\n");
        w("src/a.ts", "x");
        w("secret/b.ts", "x");
        w("node_modules/next/index.js", "x");
        w("pnpm-lock.yaml", "x");
        w("package.json", "{\"scripts\":{\"build\":\"next build\"}}");
        w("README.md", "prose");
        let r = Repo::collect(d.path());
        let paths: Vec<&str> = r.files.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(paths, vec!["package.json", "src/a.ts"]);
        assert!(r.names.contains("README.md") && r.names.contains("pnpm-lock.yaml"));
        assert!(!r.names.contains("secret/b.ts"));
    }

    #[test]
    fn path_roles_follow_shared_conventions() {
        for (p, r) in [
            ("ui/app/(authorized)/task/utils/narrativeExportUtils.ts", Role::App),
            ("app/docs/page.tsx", Role::App),
            ("docs/guide/setup.ts", Role::Docs),
            ("scripts/autoresearch/section-detection/ground-truth.json", Role::Tooling),
            ("qa-tests/maps/a.json", Role::Test),
            ("ui/eval/cases.json", Role::Test),
            ("src/__tests__/a.ts", Role::Test),
            ("src/button.test.tsx", Role::Test),
            ("tests/test_client.py", Role::Test),
            (".github/workflows/ci.yml", Role::Tooling),
            (".pulumi-config/index.ts", Role::Tooling),
            ("deploy/k8s-local/policy.yaml", Role::Tooling),
            (".storybook/main.ts", Role::Example),
            ("examples/app/tests/a.ts", Role::Example),
            ("src/button.stories.tsx", Role::Example),
            ("src/__generated__/schema.ts", Role::Generated),
            ("public/lib.min.js", Role::Generated),
            ("third_party/x/index.js", Role::Vendored),
            ("pipenv/patched/pip/_vendor/urllib3/connectionpool.py", Role::Vendored),
            ("app/assets/vendor/x.js", Role::Vendored),
        ] {
            assert_eq!(path_role(p), r, "{p}");
        }
    }

    #[test]
    fn a_technologys_own_source_and_vendored_code_are_not_its_use() {
        // In path order, as `Repo::collect` lists them.
        let r = repo(&[
            ("app/client.py", "import urllib3\nurllib3.ssl_version = 1\n"),
            ("app/third/_vendor/x.py", "import urllib3\nurllib3.ssl_version\n"),
            ("lib/urllib3/__init__.py", "from .connectionpool import HTTPConnectionPool\n"),
            ("lib/urllib3/connectionpool.py", "def f(ssl_version=None):\n    return ssl_version\n"),
            ("lib/urllib3/util.py", "import urllib3\nurllib3.ssl_version\n"),
            ("svc/__init__.py", ""),
            ("svc/urllib3/__init__.py", "import urllib3\nurllib3.ssl_version = 2\n"),
            ("svc/urllib3/proxy.py", "ssl_version = 3\n"),
        ]);
        let root = ["."];
        let purls = vec!["pkg:pypi/urllib3".to_string()];
        let h = scoped(&r, &["ssl_version"], &["pkg:pypi/urllib3"]);
        let s = Scope::new("pypi", &root, &purls, &[], &h, &r.paths).with_repo(&r);
        let files: Vec<String> = s.evidence("ssl_version", |p| r.role(p), false).files.into_iter().map(|(p, _)| p).collect();
        assert_eq!(files, vec!["app/client.py".to_string(), "svc/urllib3/__init__.py".to_string(), "svc/urllib3/proxy.py".to_string()], "a package's module for the technology uses it");
        assert!(s.own_source("lib/urllib3/util.py") && !s.own_source("svc/urllib3/proxy.py"), "a directory inside another package is that package's integration, importing or not");
        assert!(!s.counts("ssl_version", "lib/urllib3/connectionpool.py"), "its own source is not the change applied");
    }

    #[test]
    fn pinned_copies_beside_their_pin_list_are_vendored() {
        let d = tempfile::tempdir().unwrap();
        let w = |p: &str, t: &str| {
            let f = d.path().join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, t).unwrap();
        };
        w("tool/patched/patched.txt", "pip==26.2.2\n");
        w("tool/patched/__init__.py", "");
        w("tool/patched/pip/__init__.py", "");
        w("tool/patched/pip/_internal/session.py", "import ssl\n");
        // A requirements file beside the application's own package names no copy of it.
        w("requirements.txt", "requests==2.32.0\nflask>=3\n");
        w("requests/__init__.py", "");
        w("tool/core.py", "");
        let r = Repo::collect(d.path());
        assert_eq!(r.role("tool/patched/pip/_internal/session.py"), Role::Vendored);
        assert_eq!(r.role("requests/__init__.py"), Role::App, "not only pins");
        assert_eq!(r.role("tool/core.py"), Role::App);
    }

    #[test]
    fn gitattributes_linguist_lines_override_conventions() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join(".gitattributes"),
            "# comment\nlib/sdk/** linguist-generated\nscripts/release/** -linguist-vendored\nassets/** linguist-vendored=true\nassets/own.ts linguist-vendored=false\n*.ts text eol=lf\n",
        )
        .unwrap();
        let r = Repo::collect(d.path());
        assert_eq!(r.role("lib/sdk/client.ts"), Role::Generated);
        assert_eq!(r.role("scripts/release/run.ts"), Role::App, "unset marks application code");
        assert_eq!(r.role("assets/x.js"), Role::Vendored);
        assert_eq!(r.role("assets/own.ts"), Role::App, "the last matching line wins");
        assert_eq!(r.role("scripts/other.ts"), Role::Tooling, "no line matches: conventions");
    }

    #[test]
    fn roles_are_judged_inside_the_package_that_declares_the_technology() {
        let r = Repo::default();
        assert_eq!(r.role("docs/next.config.mjs"), Role::Docs, "no owner: the path's own role");
        assert_eq!(r.role_for("docs/next.config.mjs", &[".", "docs"]), Role::App, "docs/ is its own Next.js package");
        assert_eq!(r.role_for("docs/app/tests/a.ts", &[".", "docs"]), Role::Test, "conventions still apply inside it");
        assert_eq!(r.role_for("docsite/x.ts", &["docs"]), Role::App, "a prefix must end at a directory");
        assert_eq!(r.role_for("scripts/autoresearch/truth.json", &[".", "ui"]), Role::Tooling, "scripts/ does not declare it");
        assert_eq!(r.role_for("ui/app/a.ts", &[".", "ui"]), Role::App);
    }

    #[test]
    fn applied_counts_application_and_test_code_not_fixtures_or_tooling() {
        for (role, path, applied) in [
            (Role::App, "src/a.json", true),
            (Role::Test, "tests/cache.test.ts", true),
            (Role::Test, "tests/fixtures/resp.json", false),
            (Role::Tooling, ".github/workflows/ci.yml", false),
            (Role::Docs, "docs/a.ts", false),
        ] {
            assert_eq!(counts_as_applied(role, path), applied, "{path}");
        }
    }

    #[test]
    fn another_ecosystems_code_never_evidences_a_technology() {
        assert!(foreign_code("sandbox/session.py", "npm"));
        assert!(foreign_code("ui/app/page.tsx", "pypi"));
        assert!(!foreign_code("ui/app/page.tsx", "npm"));
        assert!(!foreign_code("app/main.py", "pypi"));
        for shared in ["docker-compose.yml", "package.json", "pyproject.toml", ".env.template", "schema.sql"] {
            assert!(!foreign_code(shared, "npm") && !foreign_code(shared, "pypi"), "{shared}");
        }
    }

    #[test]
    fn plain_words_are_one_lowercase_or_capitalised_word() {
        for w in ["cache", "plugins", "Comment", ".extend", "regex", "json2"] {
            assert!(plain_word(w), "{w}");
        }
        for w in ["setTimeout", "minimumCacheTTL", "z.object", "next/cache", "NODE_ENV", "eslint:recommended", "@apply", "schema.prisma", "URL"] {
            assert!(!plain_word(w), "{w}");
        }
    }

    #[test]
    fn naming_literals_follow_each_ecosystems_module_syntax() {
        let vt = naming_lits("pkg:npm/vitest");
        assert_eq!(vt[..4], ["'vitest'", "'vitest/", "\"vitest\"", "\"vitest/"]);
        for at in [
            "import { x } from 'vitest'",
            "import 'vitest/globals'",
            "await import(\"vitest\")",
            "require('vitest')",
            "vi.mock('vitest/x')",
            "vi.doMock(\"vitest\", () => ({}))",
            "await vi.importActual('vitest')",
            "/// <reference types=\"vitest\" />",
        ] {
            assert!(vt.iter().any(|l| module_naming(l) && at.contains(l.as_str())), "{at}");
        }
        for not in ["type T = 'vitest' | 'jest'", "path.resolve('vitest')", "const m = mock('vitest')"] {
            assert!(!vt.iter().any(|l| module_naming(l) && not.contains(l.as_str())), "a string is not an import: {not}");
        }
        assert_eq!(naming_lits("pkg:npm/%40playwright/test")[0], "'@playwright/test'");
        let py = naming_lits("pkg:pypi/requests");
        for named in ["import requests\n", "from requests.adapters", "\"requests>=2", "'requests'"] {
            assert!(py.iter().any(|l| named.contains(l.as_str())), "{named}");
        }
        for other in ["import requests_cache\n", "from requests_oauthlib import x", "\"requests-toolbelt>=1"] {
            assert!(!py.iter().any(|l| other.contains(l.as_str())), "{other}");
        }
        assert_eq!(naming_lits("pkg:cargo/serde"), ["serde::", "use serde::", "use serde;", "use serde as ", "extern crate serde;", "extern crate serde as "]);
    }

    /// `find` over `files` with the literals and each package's naming literals, then a scope for those packages.
    fn scoped(r: &Repo, lits: &[&str], purls: &[&str]) -> Hits {
        let mut usage = set(lits);
        usage.extend(purls.iter().flat_map(|p| naming_lits(p)));
        find(r, &usage, &set(&[]))
    }

    #[test]
    fn a_platform_global_in_production_code_is_not_an_emulators_api() {
        // gradio: happy-dom (a test DOM, imported by no code) and browser code reading `document.cookie`.
        let r = repo(&[
            ("src/auth.ts", "export function token() { return document.cookie.split(';'); }"),
            ("src/own.ts", "import { document } from './doc';\nexport const c = document.cookie;"),
            ("src/local.ts", "const document = load();\nexport const c = document.cookie;"),
            ("src/auth.test.ts", "it('reads', () => { document.cookie = 'a=1'; });"),
            ("vitest.config.ts", "export default { test: { environment: 'happy-dom' } }"),
            ("package.json", "{\"devDependencies\": {\"happy-dom\": \"20\"}}"),
        ]);
        let purls = vec!["pkg:npm/happy-dom".to_string()];
        let h = scoped(&r, &["document.cookie"], &["pkg:npm/happy-dom"]);
        let root = ["."];
        let s = Scope::new("npm", &root, &purls, &[], &h, &r.paths).with_repo(&r);
        let e = s.evidence("document.cookie", |p| path_role(p), false);
        let files: Vec<&str> = e.files.iter().map(|(p, _)| p.as_str()).collect();
        assert!(e.used, "the hits still order the queue");
        assert!(!files.contains(&"src/auth.ts"), "the browser's own document: {files:?}");
        assert!(files.contains(&"src/auth.test.ts"), "a test may run inside it: {files:?}");
        assert!(files.contains(&"src/own.ts") || files.contains(&"src/local.ts"), "a bound name is the file's own: {files:?}");
        // A literal reached through a module the file imports (`PIL.Image.open` for `Image.open`) is not a global.
        let r = repo(&[("app/img.py", "import PIL.Image\n\ndef load(p):\n    return PIL.Image.open(p)\n"), ("app/glob.py", "def f():\n    return window.Image.open(1)\n")]);
        let purls = vec!["pkg:pypi/pillow".to_string()];
        let h = scoped(&r, &["Image.open"], &["pkg:pypi/pillow"]);
        let s = Scope::new("pypi", &root, &purls, &[], &h, &r.paths).with_repo(&r);
        let files: Vec<String> = s.evidence("Image.open", |p| path_role(p), false).files.into_iter().map(|(p, _)| p).collect();
        assert_eq!(files, vec!["app/img.py".to_string()]);
    }

    #[test]
    fn binds_finds_imports_declarations_and_parameters() {
        assert!(binds("import { a, document } from 'x'", "document"));
        assert!(binds("import {\n  a,\n  document,\n} from 'x'", "document"));
        assert!(binds("import * as document from 'x'", "document"));
        assert!(binds("from m import (a, document)", "document"));
        assert!(binds("const { document } = require('x')", "document"));
        assert!(binds("let document = 1", "document"));
        assert!(binds("xs.map(document => document.cookie)", "document"));
        assert!(binds("function read(a, document) { return document.cookie; }", "document"));
        assert!(binds("const f = function (document) { return document.cookie; }", "document"));
        assert!(binds("const f = (a, document) => document.cookie", "document"));
        assert!(binds("def read(self, document):\n    return document.cookie", "document"));
        assert!(binds("class A { read(document) { return document.cookie; } }", "document"));
        assert!(!binds("if (document) { document.cookie = 'a'; }", "document"));
        assert!(!binds("set(document.cookie)", "document"));
        assert!(!binds("const c = document.cookie;", "document"));
        assert!(!binds("import x from 'y';\nwindow.document.cookie", "document"));
        assert!(!binds("const mydocument = 1; document.cookie", "document"));
    }

    #[test]
    fn only_files_that_can_use_a_technology_evidence_it() {
        let r = repo(&[
            ("src/app.ts", "const x = 1"),
            ("src/client.test.ts", "import { describe } from 'vitest'"),
            ("vitest.config.ts", "export default {}"),
            ("devenv/dashboards/table.json", "{\"cache\": true}"),
            ("public/locales/en-US/app.json", "{\"plugins\": \"Plugins\"}"),
            (".golangci.yml", "plugins: []"),
            ("package.json", "{\"devDependencies\": {\"vitest\": \"4\"}}"),
            ("sandbox/run.py", "cache = {}"),
            ("tsconfig.json", "{}"),
            ("backend/server.ts", "export {}"),
        ]);
        let purls = vec!["pkg:npm/vitest".to_string()];
        let h = scoped(&r, &[], &["pkg:npm/vitest"]);
        let lits = vec!["tsconfig.json".to_string()];
        let root = ["."];
        let s = Scope::new("npm", &root, &purls, &lits, &h, &r.paths);
        assert_eq!(s.file("src/app.ts"), Some(false), "the ecosystem's code in a package declaring it");
        assert!(!s.counts("defaultOptions", "src/app.ts"), "but it does not import a library the repository's code imports");
        assert_eq!(s.file("src/client.test.ts"), Some(true), "imports it");
        assert_eq!(s.file("vitest.config.ts"), Some(true), "its path names it");
        assert_eq!(s.file("package.json"), Some(false), "a manifest listing it: can use it, but is not about it");
        assert_eq!(s.file("tsconfig.json"), Some(false), "a file its records name: a config file it reads");
        for none in ["devenv/dashboards/table.json", "public/locales/en-US/app.json", ".golangci.yml", "sandbox/run.py"] {
            assert_eq!(s.file(none), None, "{none}");
        }
        let owners = ["frontend"];
        let s = Scope::new("npm", &owners, &purls, &lits, &h, &r.paths);
        assert_eq!(s.file("backend/server.ts"), None, "no package declaring it encloses the file");
        // No code imports it (globals, a CLI): the ecosystem's code in a package declaring it can still use it.
        let r = repo(&[("src/app.ts", "const x = 1"), ("package.json", "{\"devDependencies\": {\"vitest\": \"4\"}}")]);
        let h = scoped(&r, &[], &["pkg:npm/vitest"]);
        let s = Scope::new("npm", &root, &purls, &lits, &h, &r.paths);
        assert_eq!(s.file("src/app.ts"), Some(false), "the ecosystem's code in a package declaring it");
    }

    #[test]
    fn a_same_named_module_or_an_import_in_a_string_is_not_the_library() {
        // Effect-TS/effect: fast-check's `Random.next` matched where Effect's own `Random` module is imported; and
        // graphql-ws: an error message telling the user to `import WebSocket from 'ws'` made the client about ws.
        let r = repo(&[
            ("src/IdGenerator.ts", "import * as Random from \"../Random.ts\"\nRandom.next(1)\n// see fast-check's Random"),
            ("test/arb.test.ts", "import * as fc from \"fast-check\"\nfc.Random.next(1)"),
            ("src/client.ts", "throw new Error(\"on Node you can `import WebSocket from 'ws';` and pass it\")"),
            ("src/use/ws.ts", "import type WebSocket from 'ws';"),
            ("package.json", "{\"devDependencies\": {\"fast-check\": \"4\", \"ws\": \"8\"}}"),
        ]);
        let fc = vec!["pkg:npm/fast-check".to_string()];
        let h = scoped(&r, &["Random.next"], &["pkg:npm/fast-check"]);
        let s = Scope::new("npm", &["."], &fc, &[], &h, &r.paths);
        assert!(!s.counts("Random.next", "src/IdGenerator.ts"));
        let files: Vec<String> = s.evidence("Random.next", |p: &str| path_role(p), true).files.into_iter().map(|(p, _)| p).collect();
        assert_eq!(files, vec!["test/arb.test.ts"]);
        let ws = vec!["pkg:npm/ws".to_string()];
        let h = scoped(&r, &[], &["pkg:npm/ws"]);
        let s = Scope::new("npm", &["."], &ws, &[], &h, &r.paths);
        assert!(!s.counts("WebSocket", "src/client.ts"), "an import written in a string is no import");
        assert_eq!(s.file("src/use/ws.ts"), Some(true));
        assert!(!written_outside_comments("src/Data.ts", "/**\n * Returns an object with:\n */", "with:"));
        assert!(!written_outside_comments("t.test.ts", "encode(\"alice:secret:with:colons\")", "with:"), "inside a string");
        assert!(written_outside_comments("a.ts", "call({ with: 1 })", "with:"));
        assert!(written_outside_comments("w.yml", "    with:\n      x: 1", "with:"));
    }

    #[test]
    fn a_quoted_name_in_code_is_not_an_import() {
        // DavidHDev/react-bits: `type Falloff = 'linear' | 'smooth' | 'sharp'` in React components made them "about"
        // sharp, so its plain-word terms (`width`, `left`, `background`) were cited from component code.
        let r = repo(&[
            ("src/CursorGrid.tsx", "export type Falloff = 'linear' | 'sharp'; const width = 1"),
            ("scripts/og.js", "import sharp from 'sharp'; const width = 1"),
            ("scripts/thumbs.cjs", "const s = require(\"sharp\"); s().resize({ width: 1 })"),
            ("package.json", "{\"devDependencies\": {\"sharp\": \"^0.34.5\"}}"),
            ("tools/run.py", "import sharp\nwidth = 1"),
            ("tools/req.py", "deps = ['sharp']"),
        ]);
        let purls = vec!["pkg:npm/sharp".to_string()];
        let h = scoped(&r, &["width"], &["pkg:npm/sharp"]);
        let s = Scope::new("npm", &["."], &purls, &[], &h, &r.paths);
        assert_eq!(s.file("src/CursorGrid.tsx"), Some(false), "code in a package declaring it: can use it, not about it");
        assert_eq!(s.file("scripts/og.js"), Some(true));
        assert_eq!(s.file("scripts/thumbs.cjs"), Some(true));
        assert_eq!(s.file("package.json"), Some(false), "a manifest names it quoted");
        let files: Vec<String> = s.evidence("width", |p: &str| path_role(p), true).files.into_iter().map(|(p, _)| p).collect();
        assert_eq!(files, vec!["scripts/og.js", "scripts/thumbs.cjs"]);
        let py = vec!["pkg:pypi/sharp".to_string()];
        let h = scoped(&r, &[], &["pkg:pypi/sharp"]);
        let s = Scope::new("pypi", &["."], &py, &[], &h, &r.paths);
        assert_eq!(s.file("tools/run.py"), Some(true));
        assert_eq!(s.file("tools/req.py"), Some(false), "a quoted requirement in code is a string");
    }

    #[test]
    fn a_file_a_record_names_counts_only_in_a_package_declaring_the_technology() {
        // expo/expo: only `docs/` declares next; Expo Router's own `middleware.ts`, `Route.tsx` and `manifest.ts` are
        // not Next.js's middleware, route handler or metadata file.
        let r = repo(&[
            ("docs/middleware.ts", "export function middleware() {}"),
            ("packages/expo-server/src/utils/middleware.ts", "export function run() {}"),
            ("packages/expo-router/src/Route.tsx", "/** Returns the exports from +middleware.ts */"),
            ("tsconfig.json", "{}"),
        ]);
        let purls = vec!["pkg:npm/next".to_string()];
        let lits = vec!["middleware.ts".to_string(), "route.tsx".to_string(), "tsconfig.json".to_string()];
        let h = scoped(&r, &["middleware.ts", "strictNullChecks"], &["pkg:npm/next"]);
        let cited = |s: &Scope, lit: &str| -> Vec<String> { s.evidence(lit, |p: &str| path_role(p), true).files.into_iter().map(|(p, _)| p).collect() };
        let s = Scope::new("npm", &["docs"], &purls, &lits, &h, &r.paths);
        let e = s.evidence("middleware.ts", |p: &str| path_role(p), true);
        assert_eq!(e.files, vec![("docs/middleware.ts".to_string(), false)], "Expo's own files are not Next.js's");
        assert!(e.used);
        assert_eq!(s.file("packages/expo-router/src/Route.tsx"), Some(false), "it still orders the queue (eligibility)");
        let reach = ["docs", "packages/expo-server"];
        let via = Scope::new("npm", &["docs"], &purls, &lits, &h, &r.paths).with_reach(&reach);
        let mut c = cited(&via, "middleware.ts");
        c.sort();
        assert_eq!(c, vec!["docs/middleware.ts", "packages/expo-server/src/utils/middleware.ts"], "through a workspace dependency that declares it");
        let none = Scope::new("npm", &[], &purls, &lits, &h, &r.paths);
        assert_eq!(cited(&none, "middleware.ts").len(), 3, "no manifest says: as before");
    }

    #[test]
    fn a_namespace_needs_a_specific_literal_beside_it() {
        assert!(qualified_name("pytest.mark") && qualified_name("config.inicfg") && qualified_name("np.testing.assert_warns"));
        assert!(!qualified_name("middleware.ts") && !qualified_name("next.config.js") && !qualified_name(".extend") && !qualified_name("toBeCalled"));
        assert!(member_of("pytest.mark.parametrize", "pytest.mark") && member_of("@pytest.mark.xfail(strict=True)", "pytest.mark"));
        assert!(!member_of("next.config.js", "next.config") && !member_of("pytest.marker", "pytest.mark") && !member_of("pytest.mark", "pytest.mark"));
        let ctx = vec!["pytest_addoption".to_string()];
        let tests = "@pytest.mark.parametrize('x', [1])\ndef test_a(x): ...\n";
        let key = |t: &str| live_site_near("r.ts", t, "defaultOptions", &[], None, true);
        assert!(key("createRule({\n  defaultOptions: [],\n});"));
        assert!(key("const r = { 'defaultOptions': [] };") && key("f({ defaultOptions })") && key("x = { a, defaultOptions, b }"));
        assert!(key("rule.defaultOptions = [];") && key("type R = { name: string; defaultOptions?: unknown }"));
        assert!(!key("const defaultOptions = { a: 1 };\nconst s = defaultOptions.a;\nObject.assign({}, defaultOptions, b);"), "a variable");
        assert!(!key("function f(defaultOptions: X) {}") && !key("const defaultOptions: X = y;") && !key("g({ ...defaultOptions })"));
        assert!(!key("const v = c ? defaultOptions : 1;"), "a ternary is not a key");
        assert!(live_site_near("r.json", "{\"defaultOptions\": 1}", "defaultOptions", &[], None, true), "keyed applies to code only");
        assert!(live_site_near("r.ts", "const defaultOptions = 1;", "defaultOptions", &[], None, false), "not keyed: as before");
        let under = |t: &str, lit: &str, k: &str| live_site_under("x.yml", t, lit, &[], None, false, Some(k));
        assert!(under("rules:\n  radix: [error, as-needed]\n", "as-needed", "radix"));
        assert!(under("rules:\n  radix:\n    - error\n    - as-needed\n", "as-needed", "radix"), "block YAML");
        assert!(under("{\"radix\": [\"error\", {\"mode\": \"as-needed\"}]}", "as-needed", "radix"), "nested option object");
        assert!(!under("radix: error\narrow-parens:\n  - error\n  - as-needed\n", "as-needed", "radix"));
        assert!(!under("{\"arrow-parens\": [\"error\", \"as-needed\"], \"radix\": \"error\"}", "as-needed", "radix"));
        assert_eq!(camel_words("NextProxy"), ["next", "proxy"]);
        assert_eq!(camel_words("createI18nMiddleware"), ["create", "i18n", "middleware"]);
        assert_eq!(camel_words("HTTPServer_x"), ["httpserver", "x"]);
        let words = ["proxy".to_string()];
        let next = ["next".to_string()];
        assert!(imports_successor("import { type NextProxy, NextResponse } from 'next/server';", &next, &words));
        assert!(imports_successor("import type {\n  NextProxy,\n} from \"next/server\";", &next, &words));
        assert!(!imports_successor("import { NextResponse } from 'next/server';\nconst proxy = 1;", &next, &words));
        assert!(!imports_successor("import { createProxy } from 'http-proxy';", &next, &words));
        assert!(!imports_successor("import { NextProxy } from 'nextra';", &next, &words));
        let ai = ["ai".to_string()];
        let chat = "import {\n  streamText,\n  type UIMessage,\n} from 'ai';\nconst result = streamText({\n  model,\n  tools: { search: { x: 1 } },\n  system: systemPrompt,\n});\n";
        assert!(call_key(chat, "system", &ai));
        assert!(call_key("import { generateText as gen } from 'ai';\nawait gen<T>({ system: 'x' });", "system", &ai));
        assert!(!call_key("import { streamText } from 'ai';\nconst m = [{ role: 'system', content: 'x' }];\nconst o = { system: 1 };", "system", &ai));
        assert!(!call_key("import { streamText } from 'ai';\nfoo({ system: 1 });", "system", &ai));
        assert!(!call_key("import { streamText } from 'ai';\nstreamText({ model, // system: x\n});", "system", &ai));
        assert!(!call_key("import { streamText } from 'ai';\nstreamText({ opts: { system: 1 } });", "system", &ai), "a nested object is another API's");
        assert_eq!(config_tool("docs/vite.config.ts").as_deref(), Some("vite"));
        assert_eq!(config_tool(".prettierrc.json").as_deref(), Some("prettier"));
        assert_eq!(config_tool(".eslintrc").as_deref(), Some("eslint"));
        assert_eq!(config_tool("tsconfig.json"), None);
        assert_eq!(config_tool("src/rc.ts"), None);
        assert!(live_site_near("t.py", tests, "pytest.mark", &[], None, false), "no context asked: as before");
        assert!(!live_site_near("t.py", tests, "pytest.mark", &[], Some(&ctx), false));
        assert!(!live_site_near("t.py", tests, "pytest.mark", &[], Some(&[]), false), "no specific literal: never");
        let hook = "@pytest.mark.tryfirst\ndef pytest_addoption(parser): ...\n";
        assert!(live_site_near("p.py", hook, "pytest.mark", &[], Some(&ctx), false));
        let far = format!("def pytest_addoption(parser): ...\n{}@pytest.mark.skip\ndef test_b(): ...\n", "x = 1\n".repeat(SITE_LINES + 1));
        assert!(!live_site_near("p.py", &far, "pytest.mark", &[], Some(&ctx), false), "the hook elsewhere in the file");
        assert!(!live_site_near("p.py", "# pytest_addoption\n@pytest.mark.skip\n", "pytest.mark", &[], Some(&ctx), false), "a comment is not context");
    }

    #[test]
    fn a_name_prefix_counts_only_in_class_contexts() {
        let live = |p: &str, t: &str| live_site(p, t, "start-", &[]);
        assert!(name_prefix("start-") && name_prefix("bg-opacity-") && !name_prefix("--tw-") && !name_prefix("start"));
        let test = "it('runs', async () => {\n  const run = async (id) => {\n    executionOrder.push(`start-${id}`);\n  };\n  expect(order).toEqual(['start-[1]', `end-${2}`]);\n});\n";
        assert!(!live("src/__tests__/project.test.ts", test), "string literals in a test are not class names");
        assert!(!live("src/log.ts", "log(`start-${id}`, 'started');"));
        assert!(live("src/a.tsx", "<div className={`start-${n}`} />"));
        assert!(live("src/b.tsx", "<div\n  className={cn(\n    'flex',\n    open && `start-${n}`,\n  )}\n/>"));
        assert!(live("src/c.ts", "const v = clsx(`start-${n}`);"));
        assert!(live("src/d.ts", "const v = cva('flex items-center px-2', { variants: { s: { a: `start-${n}` } } });"));
        assert!(live("src/e.ts", "const base = `flex items-center start-${n}`;"));
        assert!(live("src/f.vue", "<div :class=\"{ 'start-[2px]': x }\"></div>"));
        assert!(live("src/g.vue", "<style>\n.a { @apply start-[2px]; }\n</style>"));
        assert!(live("src/h.css", ".a { --x: start-[2px]; }"), "a stylesheet is its context");
        assert!(live("index.html", "<div class=\"start-[2px]\"></div>"));
    }

    #[test]
    fn a_file_name_literal_is_live_only_as_the_file() {
        assert!(file_name("middleware.ts") && file_name("next.config.js") && file_name(".eslintrc.json"));
        assert!(!file_name("z.object") && !file_name("pytest.mark") && !file_name("prisma/schema.prisma") && !file_name(".ts"));
        assert!(live_site("src/middleware.ts", "export {}", "middleware.ts", &[]));
        assert!(!live_site("astro.config.mjs", "plugins: ['./src/plugins/og.middleware.ts', 'middleware.ts']", "middleware.ts", &[]));
    }

    #[test]
    fn a_deprecated_literal_is_live_outside_comments_and_away_from_its_replacement() {
        let old = "react-native/Libraries/Core/InitializeCore";
        let new = vec!["react-native/setup-env".to_string()];
        let fallback = "try {\n  require('react-native/setup-env');\n} catch {\n  // NOTE: fallback for React Native < 0.87\n  require('react-native/Libraries/Core/InitializeCore');\n}\n";
        assert!(!live_site("src/setup.ts", fallback, old, &new), "kept only as a fallback beside the replacement");
        assert!(live_site("src/setup.ts", fallback, old, &[]), "with no replacement known, it is a use");
        let far = format!("require('react-native/setup-env');\n{}require('react-native/Libraries/Core/InitializeCore');\n", "x();\n".repeat(SITE_LINES + 1));
        assert!(live_site("src/a.ts", &far, old, &new), "the replacement elsewhere in the file: this site has not moved");
        let commented = "/** Loads `react-native/Libraries/Core/InitializeCore` first. */\nconst url = 'http://x';// react-native/Libraries/Core/InitializeCore\n";
        assert!(!live_site("src/b.ts", commented, old, &new), "comments only");
        assert!(live_site("src/c.ts", "const u = 'http://react-native/Libraries/Core/InitializeCore';", old, &new), "`//` inside a string is not a comment");
        assert!(!live_site("conf.yaml", "# toBeCalledWith\nkey: 1", "toBeCalledWith", &[]));
        assert!(live_site("app/middleware.ts", "export default function m() {}", "middleware.ts", &[]), "the file of that name is its use");
        assert!(!live_site("src/a.ts", "x.toBeCalledWithArgs()", "toBeCalledWith", &[]), "whole literal only");
        let names = vec!["chat".to_string()];
        assert!(loads_only("from 'chat", &names) && loads_only("require(\"chat\")", &names) && loads_only("chat", &names));
        assert!(!loads_only("from 'chat/ai", &names) && !loads_only("toAiMessages", &names));
    }

    #[test]
    fn paths_name_packages_by_directory_head_or_extension() {
        let h = Hits::default();
        let s = |purl: &str| Scope::new("npm", &[], &[purl.to_string()], &[], &h, &[]).path_names_for_test();
        let eslint = s("pkg:npm/eslint");
        assert!(eslint(".eslintrc.json") && eslint("eslint.config.js") && !eslint("src/lint.ts"));
        let tw = s("pkg:npm/tailwindcss");
        assert!(tw("tailwind.config.js") && tw("src/tailwindcss/theme.css"));
        let pw = s("pkg:npm/%40playwright/test");
        assert!(pw("playwright.config.ts") && pw("e2e/playwright/a.ts") && !pw("src/test/a.ts"), "the scope, not `test`");
        let prisma = s("pkg:npm/prisma");
        assert!(prisma("db/schema.prisma") && prisma("prisma/seed.ts"));
        let icons = s("pkg:npm/react-icons");
        assert!(!icons("src/react/app.tsx"), "`react` is a prefix of react-icons at a word boundary only");
    }

    #[test]
    fn a_plain_word_counts_only_where_the_technology_is_named_and_named_files_come_first() {
        let r = repo(&[
            ("src/a/cache.ts", "export const cache = new Map(); test.describe('x')"),
            ("src/b/store.test.ts", "import { vi } from 'vitest'; const cache = vi.fn(); describe('y')"),
            ("src/c/helper.ts", "beforeAll(() => {}); const cache = 1"),
            ("tests/d/spec.test.ts", "import { test } from 'vitest'; beforeAll(() => {}); test.describe('z')"),
        ]);
        let purls = vec!["pkg:npm/vitest".to_string()];
        let h = scoped(&r, &["cache", "beforeAll", "test.describe"], &["pkg:npm/vitest"]);
        let s = Scope::new("npm", &[], &purls, &[], &h, &r.paths);
        let role = |p: &str| path_role(p);
        let e = s.evidence("cache", role, true);
        assert_eq!(e.files, vec![("src/b/store.test.ts".to_string(), true)], "a plain word, only in the file importing vitest");
        assert!(e.used && e.app, "it still orders the queue, as application code");
        let e = s.evidence("beforeAll", role, true);
        let files: Vec<&str> = e.files.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(files, vec!["tests/d/spec.test.ts"], "an identifier only where vitest is imported, not a helper's own `beforeAll`");
        assert!(e.used && e.app, "the helper still orders the queue");
        let e = s.evidence("test.describe", role, true);
        let files: Vec<&str> = e.files.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(files, vec!["tests/d/spec.test.ts"], "the whole literal, where vitest is imported; other code imports its own `test`");
        let r = repo(&[("src/a.ts", "describe('x')"), ("src/b.test.ts", "import 'vitest'; describe('y')")]);
        let h = scoped(&r, &["test.describe"], &["pkg:npm/vitest"]);
        let s = Scope::new("npm", &[], &purls, &[], &h, &r.paths);
        let e = s.evidence("test.describe", role, true);
        assert!(e.files.is_empty(), "a plain-word tail is not the literal, even where vitest is imported: {:?}", e.files);
        assert!(e.used, "it still orders the queue");
    }

    #[test]
    fn a_term_is_cited_only_from_files_holding_it() {
        // udecode/plate: `z.properties` was cited from files holding only `node.properties`, and typescript-eslint's
        // `defaultOptions` from a local `const defaultOptions` in a package that does not import it.
        let r = repo(&[
            ("src/schema.ts", "import { z } from 'zod'; const s = z.object({}); node.properties.x = 1"),
            ("src/hast.ts", "export const f = (node) => node.properties"),
            ("src/scroll.ts", "const defaultOptions = { block: 'nearest' }"),
            ("src/rule.ts", "import { ESLintUtils } from '@typescript-eslint/utils'; export const r = { defaultOptions: [] }"),
            ("src/view.tsx", "<div className=\"overflow-ellipsis\" />"),
            ("tsconfig.json", "{\"compilerOptions\": {\"strictNullChecks\": true}}"),
            ("src/spec.test.ts", "import { vi } from 'vitest'; expect(f).toBeCalledWith(1)"),
            ("src/jest.test.ts", "expect(f).toBeCalledWith(1)"),
        ]);
        let role = |p: &str| path_role(p);
        let zod = vec!["pkg:npm/zod".to_string()];
        let h = scoped(&r, &["z.properties", "z.object"], &["pkg:npm/zod"]);
        let s = Scope::new("npm", &[], &zod, &[], &h, &r.paths);
        let e = s.evidence("z.properties", role, true);
        assert!(e.files.is_empty() && e.used, "its plain-word tail orders the queue but is not the term: {:?}", e.files);
        assert_eq!(s.evidence("z.object", role, true).files, vec![("src/schema.ts".to_string(), true)]);

        let tse = vec!["pkg:npm/typescript-eslint".to_string(), "pkg:npm/%40typescript-eslint/utils".to_string()];
        let lits = vec!["defaultOptions".to_string(), "tsconfig.json".to_string()];
        let h = scoped(&r, &["defaultOptions", "strictNullChecks"], &["pkg:npm/typescript-eslint", "pkg:npm/%40typescript-eslint/utils"]);
        let s = Scope::new("npm", &[], &tse, &lits, &h, &r.paths);
        for e in [s.evidence("defaultOptions", role, true), s.exact_evidence("defaultOptions", role, true)] {
            assert_eq!(e.files, vec![("src/rule.ts".to_string(), true)], "not a local constant in code that only could use it");
            assert!(e.used);
        }
        assert_eq!(s.evidence("strictNullChecks", role, true).files, vec![("tsconfig.json".to_string(), false)], "a file its records name");

        let tw = vec!["pkg:npm/tailwindcss".to_string()];
        let h = scoped(&r, &["overflow-ellipsis"], &["pkg:npm/tailwindcss"]);
        let s = Scope::new("npm", &[], &tw, &[], &h, &r.paths);
        assert_eq!(s.exact_evidence("overflow-ellipsis", role, true).files, vec![("src/view.tsx".to_string(), false)], "no code declares a class name");

        let vt = vec!["pkg:npm/vitest".to_string()];
        let h = scoped(&r, &["expect.toBeCalledWith"], &["pkg:npm/vitest"]);
        let s = Scope::new("npm", &[], &vt, &[], &h, &r.paths);
        let e = s.evidence("expect.toBeCalledWith", role, true);
        assert_eq!(e.files, vec![("src/spec.test.ts".to_string(), true)], "an identifier tail is the call, where vitest is imported");
        assert!(s.exact_evidence("expect.toBeCalledWith", role, true).files.is_empty());
    }

    #[test]
    fn identifiers_are_single_tokens_of_more_than_one_word() {
        for y in ["defaultOptions", "toBeCalledWith", ".safeParse", "ES2022", "_internal", "$state"] {
            assert!(identifier(y), "{y}");
        }
        for n in ["cache", ".extend", "Comment", "z.object", "overflow-ellipsis", "next/image", "tsconfig.json", "2fa"] {
            assert!(!identifier(n), "{n}");
        }
    }

    #[test]
    fn evidence_lists_application_files_first() {
        let r = repo(&[
            ("scripts/autoresearch/truth.json", "PageNumber"),
            ("qa-tests/a.ts", "PageNumber"),
            ("ui/lib/export.ts", "import { PageNumber } from 'docx'"),
            ("ui/app/b.ts", "PageNumber.CURRENT"),
        ]);
        let h = find(&r, &set(&["PageNumber"]), &set(&[]));
        assert_eq!(h.usage["PageNumber"], vec!["ui/app/b.ts", "ui/lib/export.ts", "qa-tests/a.ts", "scripts/autoresearch/truth.json"]);
    }

    #[test]
    fn sample_counts_use_the_ranking_rule_per_repository() {
        let a = repo(&[("a.ts", "import { cacheLife } from 'next/cache'"), ("middleware.ts", "export {}")]);
        let b = repo(&[("b.ts", "const cacheLifeX = 1; images: { minimumCacheTTL: 1 }")]);
        let terms: Vec<String> = ["cacheLife()", "`next/cache`", "images.minimumCacheTTL", "middleware.ts", "abc", "unused"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let c = sample_counts(&[a, b], &terms);
        assert_eq!(c["cacheLife()"], 1, "cleaned to cacheLife; cacheLifeX is not a token match");
        assert_eq!(c["`next/cache`"], 1);
        assert_eq!(c["images.minimumCacheTTL"], 1, "tail token");
        assert_eq!(c["middleware.ts"], 1, "file name");
        assert_eq!(c["abc"], 0, "too short to match at the edge");
        assert_eq!(c["unused"], 0);
        assert_eq!(c.len(), 6);
    }
}
