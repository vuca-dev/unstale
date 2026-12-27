//! Lockfile advisories: every resolved package version in the project's lockfiles, transitive ones included, checked
//! against OSV (`api.osv.dev`, one batch request per 1,000 package versions, then one request per advisory not
//! cached at its current `modified` time). No model call and no unstale service: OSV sees public package names and
//! versions, as from `npm audit` or `pip-audit`, and no source.
//!
//! This is the one reading of transitive packages, and it never makes them technologies: it reports advisories,
//! grouped under the direct dependency that pulls each package in. Only what calls for action is shown (the rest is
//! counted): an advisory on an installed version is surfaced when at least one holds:
//! - (a) critical or high severity, and the package is in the runtime (non-dev) closure of a project manifest the lockfile installs (an application's, or a library's: its
//!   dependencies install and run with it), not a CI, test or example manifest's;
//! - (b) a fixed version exists but every one is refused by a range that requires the package (a parent's range, the
//!   manifest's exact pin) or by a root override or resolution, so an update PR cannot apply it alone;
//! - (c) no fixed version exists for the installed one (replace or mitigate); a moderate one only on a direct
//!   runtime dependency;
//! - (d) published within `FRESH_DAYS`.
//!
//! A package only dev dependencies reach is never shown for a low, moderate or unrated advisory.
//!
//! A direct npm runtime dependency that nothing in the code or configuration names and no package requires reads as
//! unused (`removable`): its lines say removing it clears them, not "at runtime" or "fix blocked".
//!
//! Read at the network moments (`init`/`status`, `sync`/`run`), cached a day per package version and per advisory
//! revision; outputs read the cache only. `UNSTALE_NO_REGISTRY=1` turns it off.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;

use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::privacy::Seen;
use crate::stack::Stack;
use crate::util;

/// A batch answer per package version is asked again after this long.
const FRESH_SECS: u64 = 24 * 3600;
/// (d): an advisory published this recently is news whatever its other properties. 30 days: one monthly update
/// cycle. Past it, an admitted fix is what update PRs and audit alerts already carry, and a, b or c decides. On the
/// OpenHands lockfile 60 days showed 57 of 100 advisories (dev-tool denial of service, mostly); 30 days, see the vault.
pub const FRESH_DAYS: i64 = 30;
const BATCH: usize = 1000;
const OSV: &str = "https://api.osv.dev/v1";

// ------------------------------------------------------------------------------------------------- lockfile graphs

#[derive(Debug, Default)]
pub struct Graph {
    /// The lockfile, relative to the repository root.
    pub file: String,
    pub eco: &'static str,
    nodes: Vec<Node>,
    by_key: BTreeMap<String, usize>,
}

#[derive(Debug, Default)]
struct Node {
    name: String,
    version: String,
    /// A project of this repository (an importer, a workspace member): its directory relative to the repository
    /// root. Not queried; its edges are the direct dependencies.
    local: Option<String>,
    /// A project published for others (`stack::Kind::Library`): a range it declares reaches every installer, so a
    /// refused fix is named against it before an application of the repository that declares the same.
    published: bool,
    /// Installed from somewhere other than the public registry (a private registry, git, a tarball or a path): its
    /// name is never sent.
    private: bool,
    /// Where the lockfile says it came from (`privacy`).
    seen: Seen,
    /// Cargo member classification and usage-role result, used for runtime-root selection.
    cargo_runtime_root: bool,
    edges: Vec<Edge>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DependencyKind {
    Runtime,
    Development,
    Build,
    Unknown,
}

#[derive(Debug)]
struct Edge {
    to: usize,
    /// The range the parent requires, when the lockfile records it.
    range: Option<String>,
    /// Kept for the existing npm removable-dependency behavior.
    dev: bool,
    kind: DependencyKind,
    /// Optional dependencies and target-specific declarations are not unconditional evidence.
    conditional: bool,
    target: Option<String>,
}

impl AsRef<Graph> for Graph {
    fn as_ref(&self) -> &Graph {
        self
    }
}

impl Graph {
    fn new(file: &str, eco: &'static str) -> Graph {
        Graph { file: file.into(), eco, ..Default::default() }
    }
    fn node(&mut self, key: &str, name: &str, version: &str) -> usize {
        if let Some(&i) = self.by_key.get(key) {
            if self.nodes[i].name.is_empty() {
                self.nodes[i].name = name.into();
                self.nodes[i].version = version.into();
            }
            return i;
        }
        self.nodes.push(Node { name: name.into(), version: version.into(), ..Default::default() });
        self.by_key.insert(key.into(), self.nodes.len() - 1);
        self.nodes.len() - 1
    }
    fn local(&mut self, dir: &str) -> usize {
        let i = self.node(&format!("local:{dir}"), "", "");
        self.nodes[i].local = Some(dir.into());
        i
    }
    fn cargo_local(&mut self, dir: &str, kind: crate::stack::Kind, runtime_root: bool) -> usize {
        let i = self.local(dir);
        self.nodes[i].published = kind == crate::stack::Kind::Library;
        self.nodes[i].cargo_runtime_root = runtime_root;
        i
    }
    fn edge(&mut self, from: usize, to: usize, range: Option<&str>, dev: bool) {
        if from != to {
            self.nodes[from].edges.push(Edge {
                to,
                range: range.map(String::from),
                dev,
                kind: if dev { DependencyKind::Development } else { DependencyKind::Runtime },
                conditional: false,
                target: None,
            });
        }
    }
    fn cargo_edge(
        &mut self,
        from: usize,
        to: usize,
        range: Option<&str>,
        kind: DependencyKind,
        conditional: bool,
        target: Option<&str>,
    ) {
        if from == to {
            return;
        }
        let edge = Edge {
            to,
            range: range.map(String::from),
            dev: kind == DependencyKind::Development,
            kind,
            conditional,
            target: target.map(String::from),
        };
        if let Some(existing) = self.nodes[from].edges.iter_mut().find(|e| e.to == to && e.kind == DependencyKind::Unknown) {
            *existing = edge;
        } else {
            self.nodes[from].edges.push(edge);
        }
    }
    fn saw(&mut self, i: usize, seen: Seen) {
        let n = &mut self.nodes[i];
        n.seen = n.seen.and(seen);
        n.private |= seen == Seen::Elsewhere;
    }
    /// Every version the lockfile installs, by package name (projects of the repository left out).
    pub fn installed(&self) -> BTreeMap<String, BTreeSet<String>> {
        let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for n in self.nodes.iter().filter(|n| n.local.is_none() && !n.name.is_empty() && !n.version.is_empty()) {
            out.entry(n.name.clone()).or_default().insert(n.version.clone());
        }
        out
    }
    /// The public package versions a project of the repository depends on directly.
    pub fn direct(&self) -> BTreeSet<(String, String)> {
        self.nodes
            .iter()
            .filter(|n| n.local.is_some())
            .flat_map(|n| n.edges.iter().map(|e| &self.nodes[e.to]))
            .filter(|n| n.local.is_none() && !n.private && !n.name.is_empty() && !n.version.is_empty())
            .map(|n| (n.name.clone(), n.version.clone()))
            .collect()
    }
    /// The package versions to query: every public package version (not a project of the repository, not one
    /// installed from elsewhere than the public registry, not a name a project of the repository has).
    pub fn packages(&self) -> BTreeSet<(String, String)> {
        self.nodes
            .iter()
            .filter(|n| n.local.is_none() && !n.private && !n.name.is_empty() && !n.version.is_empty()).map(|n| (n.name.clone(), n.version.clone())).collect()
    }
}

/// `a/b` joined with `../c` → `a/c`; `.` for the root.
fn join_dir(base: &str, rel: &str) -> String {
    let mut parts: Vec<&str> = base.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    for p in rel.split('/') {
        match p {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    if parts.is_empty() { ".".into() } else { parts.join("/") }
}

/// `package-lock.json` / `npm-shrinkwrap.json` v2 and v3 (`packages`), resolved the way Node does: from the
/// requiring package's directory up through each enclosing `node_modules`.
pub fn npm_lock(text: &str, lock_dir: &str, file: &str) -> Graph {
    let mut g = Graph::new(file, "npm");
    let Ok(v) = serde_json::from_str::<Value>(text) else { return g };
    let Some(pk) = v.get("packages").and_then(Value::as_object) else { return g };
    let mut idx: BTreeMap<&str, usize> = BTreeMap::new();
    for (key, meta) in pk {
        let i = if !key.contains("node_modules/") {
            g.local(&join_dir(lock_dir, key))
        } else if meta.get("link").and_then(Value::as_bool) == Some(true) {
            g.local(&join_dir(lock_dir, meta.get("resolved").and_then(Value::as_str).unwrap_or("")))
        } else {
            let name = meta.get("name").and_then(Value::as_str).unwrap_or_else(|| key.rsplit_once("node_modules/").map(|(_, n)| n).unwrap_or(key));
            let ver = meta.get("version").and_then(Value::as_str).unwrap_or("");
            let i = g.node(&format!("npm:{key}"), name, ver);
            if let Some(u) = meta.get("resolved").and_then(Value::as_str) {
                g.saw(i, Seen::npm_url(u));
            }
            i
        };
        idx.insert(key.as_str(), i);
    }
    let resolve = |from: &str, dep: &str| -> Option<usize> {
        let mut base = from.to_string();
        loop {
            let cand = if base.is_empty() { format!("node_modules/{dep}") } else { format!("{base}/node_modules/{dep}") };
            if let Some(&i) = idx.get(cand.as_str()) {
                return Some(i);
            }
            if base.is_empty() {
                return None;
            }
            base = match base.rfind("/node_modules/") {
                Some(at) => base[..at].to_string(),
                None => String::new(),
            };
        }
    };
    let mut edges = vec![];
    for (key, meta) in pk {
        // A link's own entry carries no dependencies; the workspace directory's entry does.
        let from = idx[key.as_str()];
        let local = !key.contains("node_modules/");
        for (sec, dev) in [("dependencies", false), ("optionalDependencies", false), ("peerDependencies", false), ("devDependencies", true)] {
            if dev && !local {
                continue;
            }
            for (dep, range) in meta.get(sec).and_then(Value::as_object).into_iter().flatten() {
                if let Some(to) = resolve(key, dep) {
                    edges.push((from, to, range.as_str().map(String::from), dev));
                }
            }
        }
    }
    for (f, t, r, d) in edges {
        g.edge(f, t, r.as_deref(), d);
    }
    g
}

/// `pnpm-lock.yaml` v6 and v9 (the last YAML document: pnpm 11 writes its own lock first): importers with their
/// specifiers, and `snapshots` (v9) or `packages` (v6) for what each package version depends on.
pub fn pnpm_lock(text: &str, lock_dir: &str, file: &str) -> Graph {
    let doc = text.rsplit("\n---\n").next().unwrap_or(text);
    let mut g = Graph::new(file, "npm");
    let split = |key: &str| -> Option<(String, String)> {
        let key = key.trim_start_matches('/');
        let at = key.get(1..)?.find('@')? + 1;
        let ver = crate::stack::clean_pnpm_version(&key[at + 1..])?;
        Some((key[..at].to_string(), ver.to_string()))
    };
    let mut pkg = |g: &mut Graph, key: &str| -> Option<usize> {
        let key = key.trim_start_matches('/');
        let (name, ver) = split(key)?;
        Some(g.node(&format!("pnpm:{key}"), &name, &ver))
    };
    // A dependency's value: `1.2.3(peer@1)`, an alias `other@1.2.3`, or `link:../dir`.
    let target = |g: &mut Graph, pkg: &mut dyn FnMut(&mut Graph, &str) -> Option<usize>, from_dir: &str, name: &str, val: &str| -> Option<usize> {
        let val = val.trim().trim_matches(['\'', '"']);
        if let Some(rel) = val.strip_prefix("link:") {
            return Some(g.local(&join_dir(from_dir, rel)));
        }
        if val.starts_with(|c: char| c.is_ascii_digit()) { pkg(g, &format!("{name}@{val}")) } else { pkg(g, val) }
    };
    const SECTIONS: &[(&str, bool)] = &[("dependencies", false), ("optionalDependencies", false), ("devDependencies", true)];
    let mut stack: Vec<(usize, String)> = vec![];
    // Importer edges wait for their `version:` line; the `specifier:` line comes first.
    let mut spec: Option<String> = None;
    // `catalogs:` (pnpm 9 catalogs): the range a `catalog:` / `catalog:<name>` specifier stands for, by (catalog,
    // package). Resolved after the walk, so the section's place in the file does not matter.
    let mut catalogs: BTreeMap<(String, String), String> = BTreeMap::new();
    for raw in crate::stack::yaml_flow_lines(doc) {
        let t = raw.trim_end();
        if t.trim().is_empty() || t.trim_start().starts_with('#') {
            continue;
        }
        let indent = t.len() - t.trim_start().len();
        let Some((k, val)) = crate::stack::split_key(t.trim_start()) else { continue };
        while stack.last().is_some_and(|(i, _)| *i >= indent) {
            stack.pop();
        }
        let path: Vec<String> = stack.iter().map(|(_, k)| k.clone()).collect();
        let p: Vec<&str> = path.iter().map(String::as_str).collect();
        match (p.as_slice(), val) {
            (["importers"], _) => {
                g.local(&join_dir(lock_dir, &k));
            }
            (["catalogs", cat, name], Some(v)) if k == "specifier" => {
                catalogs.insert((cat.to_string(), name.to_string()), v.trim_matches(['\'', '"']).to_string());
            }
            (["importers", imp, sec, name], Some(v)) if SECTIONS.iter().any(|s| s.0 == *sec) => {
                if k == "specifier" {
                    spec = Some(v.trim_matches(['\'', '"']).to_string());
                } else if k == "version" {
                    let dir = join_dir(lock_dir, imp);
                    let from = g.local(&dir);
                    if let Some(to) = target(&mut g, &mut pkg, &dir, name, v) {
                        let dev = SECTIONS.iter().any(|s| s.0 == *sec && s.1);
                        g.edge(from, to, spec.take().as_deref(), dev);
                    }
                }
            }
            (["snapshots" | "packages"], _) => {
                pkg(&mut g, &k);
            }
            // `resolution: {tarball: …}` (a registry other than the default one names its URL), `{type: git, …}` or
            // `{type: directory, …}`: not the default registry.
            (["packages", key], Some(v)) if k == "resolution" && (v.contains("tarball:") || v.contains("type:")) => {
                let tarball = v.split_once("tarball:").map(|(_, r)| r.trim().trim_end_matches('}').split(',').next().unwrap_or("").trim().trim_matches(['\'', '"']).to_string());
                if let Some(i) = pkg(&mut g, key) {
                    g.saw(i, tarball.map_or(Seen::Elsewhere, |u| Seen::npm_url(&u)));
                }
            }
            (["packages", key, "resolution"], Some(v)) if k == "tarball" || k == "type" => {
                if let Some(i) = pkg(&mut g, key) {
                    g.saw(i, if k == "tarball" { Seen::npm_url(v.trim_matches(['\'', '"'])) } else { Seen::Elsewhere });
                }
            }
            (["snapshots" | "packages", key, "dependencies" | "optionalDependencies"], Some(v)) => {
                if let (Some(from), dir) = (pkg(&mut g, key), lock_dir.to_string())
                    && let Some(to) = target(&mut g, &mut pkg, &dir, &k, v)
                {
                    g.edge(from, to, None, false);
                }
            }
            _ => {}
        }
        if val.is_none() {
            stack.push((indent, k));
        }
    }
    for i in 0..g.nodes.len() {
        for e in 0..g.nodes[i].edges.len() {
            let to = g.nodes[i].edges[e].to;
            let Some(cat) = g.nodes[i].edges[e].range.as_deref().and_then(|r| r.strip_prefix("catalog:")) else { continue };
            let cat = if cat.is_empty() { "default" } else { cat };
            g.nodes[i].edges[e].range = catalogs.get(&(cat.to_string(), g.nodes[to].name.clone())).cloned();
        }
    }
    g
}

/// `yarn.lock` (v1 and Berry). The lockfile states each entry's ranges and dependencies; the projects and their dev
/// dependencies come from the `package.json` files it covers (`manifests`: directory relative to the repository
/// root, parsed manifest).
pub fn yarn_lock(text: &str, file: &str, manifests: &[(String, Value)]) -> Graph {
    let mut g = Graph::new(file, "npm");
    let bare = |r: &str| r.trim().trim_matches('"').trim_start_matches("npm:").to_string();
    let mut by_spec: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut deps: Vec<(usize, String, String)> = vec![];
    let mut cur: Option<usize> = None;
    let mut specs: Vec<(String, String)> = vec![];
    // The package an alias entry installs (`alias@npm:real@range`).
    let mut real: Option<String> = None;
    let mut unnamed = false;
    let mut in_deps = false;
    for line in text.lines() {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        if !line.starts_with(' ') {
            specs = line
                .trim_end_matches(':')
                .split(", ")
                .filter_map(|s| {
                    let s = s.trim().trim_matches('"');
                    let at = s.get(1..)?.find('@')? + 1;
                    Some((s[..at].to_string(), bare(&s[at + 1..])))
                })
                .collect();
            let npm_range = line.split(", ").next().and_then(|s| {
                let s = s.trim().trim_end_matches(':').trim_matches('"');
                s.get(1..)?.split_once('@')?.1.strip_prefix("npm:").map(String::from)
            });
            real = npm_range.as_deref().and_then(yarn_alias_target).map(String::from);
            // `alias@npm:real` names no version, so it reads like a range: the entry's resolution says which package.
            unnamed = npm_range.is_some() && real.is_none();
            cur = None;
            in_deps = false;
            continue;
        }
        let t = line.trim();
        let indent = line.len() - line.trim_start().len();
        if indent <= 2 {
            in_deps = t == "dependencies:" || t == "optionalDependencies:";
            let v = t.strip_prefix("version ").or_else(|| t.strip_prefix("version: "));
            if let (Some(v), Some((key, _))) = (v, specs.first())
                && !specs.iter().any(|(_, r)| r.starts_with("workspace:"))
            {
                let v = v.trim_matches('"');
                // An alias entry (`alias@npm:real@range`, read here as `real@range`) installs `real`: the alias is
                // only the install name, and is often a squatted package of its own on the registry.
                let name = real.as_deref().unwrap_or(key);
                let i = g.node(&format!("yarn:{name}@{v}"), name, v);
                for s in &specs {
                    by_spec.insert(s.clone(), i);
                }
                cur = Some(i);
            }
            // v1 fields sit at two spaces, beside `version`: where the tarball came from (`privacy`).
            if let (Some(u), Some(i)) = (t.strip_prefix("resolved "), cur) {
                g.saw(i, Seen::npm_url(u.trim_matches('"')));
            }
            // The installed package by its resolution (Berry `resolution: "real@npm:1.0.0"`, v1 registry tarball
            // `…/real/-/real-1.0.0.tgz`), for an `npm:` entry whose spec names no target.
            if unnamed && let Some(i) = cur {
                let resolved = t.strip_prefix("resolution: ").map(|r| r.trim_matches('"')).and_then(|r| r.get(1..)?.find("@npm:").map(|at| r[..at + 1].to_string()));
                let resolved = resolved.or_else(|| t.strip_prefix("resolved ").and_then(|u| tarball_package(u.trim_matches('"'))));
                if let Some(name) = resolved {
                    g.nodes[i].name = name;
                }
            }
        } else if in_deps && let Some(i) = cur {
            let (n, r) = t.split_once(": ").or_else(|| t.split_once(' ')).unwrap_or((t, ""));
            deps.push((i, n.trim_matches('"').to_string(), bare(r)));
        }
    }
    for (i, n, r) in deps {
        if let Some(&to) = by_spec.get(&(n, r.clone())) {
            g.edge(i, to, Some(&r), false);
        }
    }
    let local_by_name: BTreeMap<String, String> = manifests.iter().filter_map(|(d, m)| Some((m.get("name")?.as_str()?.to_string(), d.clone()))).collect();
    for (dir, m) in manifests {
        let from = g.local(dir);
        for (sec, dev) in [("dependencies", false), ("optionalDependencies", false), ("devDependencies", true)] {
            for (n, r) in m.get(sec).and_then(Value::as_object).into_iter().flatten() {
                let r = bare(r.as_str().unwrap_or(""));
                if let Some(&to) = by_spec.get(&(n.clone(), r.clone())) {
                    g.edge(from, to, Some(&r), dev);
                } else if let Some(d) = local_by_name.get(n) {
                    let to = g.local(d);
                    g.edge(from, to, None, dev);
                }
            }
        }
    }
    g
}

/// The package a Yarn alias range installs, `npm:` already stripped (`real@^1`, `@scope/real@1`); `None` for a plain
/// range (`^1`).
fn yarn_alias_target(range: &str) -> Option<&str> {
    let at = range.get(1..)?.find('@')? + 1;
    Some(&range[..at]).filter(|n| !n.is_empty())
}

/// The package a registry tarball URL serves (`https://registry.yarnpkg.com/@scope/pkg/-/pkg-1.0.0.tgz` →
/// `@scope/pkg`); `None` for a URL of another shape.
fn tarball_package(url: &str) -> Option<String> {
    let path = url.split(['#', '?']).next()?.split_once("/-/")?.0;
    let mut segs = path.rsplit('/');
    let name = segs.next().filter(|n| !n.is_empty() && !n.contains(':'))?;
    match segs.next().map(|s| s.replace("%40", "@")) {
        Some(scope) if scope.starts_with('@') => Some(format!("{scope}/{name}")),
        _ => Some(name.to_string()),
    }
}

/// `bun.lock` (Bun 1.2+ text lockfile): `workspaces` holds each project's declared ranges (`catalog:` resolved
/// through the lockfile's own `catalog` / `catalogs` copy), `packages` maps install paths (`stack::bun_path`) to
/// `[identity, registry URL, metadata, integrity]`. A dependency resolves as Node does: from the requiring
/// package's install path up to the root; a workspace's own copies sit under its package name.
pub fn bun_lock(text: &str, lock_dir: &str, file: &str) -> Graph {
    use crate::stack::{bun_ident, bun_path};
    let mut g = Graph::new(file, "npm");
    let Some(v) = crate::stack::jsonc(text) else { return g };
    let empty = serde_json::Map::new();
    let pk = v.get("packages").and_then(Value::as_object).unwrap_or(&empty);
    let catalogs = crate::stack::Catalogs::from_json(&v);
    let mut idx: BTreeMap<&str, usize> = BTreeMap::new();
    for (key, e) in pk {
        let Some((name, spec)) = e.get(0).and_then(Value::as_str).and_then(bun_ident) else { continue };
        let i = if let Some(path) = spec.strip_prefix("workspace:") {
            g.local(&join_dir(lock_dir, path))
        } else if let Some(ver) = crate::util::parse_version(spec) {
            let i = g.node(&format!("bun:{key}"), name, &ver.to_string());
            if let Some(u) = e.get(1).and_then(Value::as_str).filter(|u| !u.is_empty()) {
                g.saw(i, Seen::npm_url(u));
            }
            i
        } else {
            // A git, tarball or path source.
            let i = g.node(&format!("bun:{key}"), name, "");
            g.saw(i, Seen::Elsewhere);
            i
        };
        idx.insert(key.as_str(), i);
    }
    // The package `dep` resolves to from the install path `from` (names, `bun_path`).
    let resolve = |from: &[&str], dep: &str| -> Option<usize> {
        (0..=from.len()).rev().find_map(|n| {
            let key = from[..n].iter().chain([&dep]).copied().collect::<Vec<_>>().join("/");
            idx.get(key.as_str()).copied()
        })
    };
    let mut edges = vec![];
    for (dir, w) in v.get("workspaces").and_then(Value::as_object).into_iter().flatten() {
        let from = g.local(&join_dir(lock_dir, dir));
        let base: Vec<&str> = w.get("name").and_then(Value::as_str).filter(|_| !dir.is_empty()).into_iter().collect();
        for (sec, dev) in [("dependencies", false), ("optionalDependencies", false), ("peerDependencies", false), ("devDependencies", true)] {
            for (dep, range) in w.get(sec).and_then(Value::as_object).into_iter().flatten() {
                let range = range.as_str().map(|r| catalogs.resolve(dep, r).unwrap_or(r).to_string());
                if let Some(to) = resolve(&base, dep) {
                    edges.push((from, to, range, dev));
                }
            }
        }
    }
    for (key, e) in pk {
        let (Some(&from), Some(meta)) = (idx.get(key.as_str()), e.as_array().and_then(|a| a.iter().find(|x| x.is_object()))) else { continue };
        let path = bun_path(key);
        for sec in ["dependencies", "optionalDependencies", "peerDependencies"] {
            for (dep, range) in meta.get(sec).and_then(Value::as_object).into_iter().flatten() {
                if let Some(to) = resolve(&path, dep) {
                    edges.push((from, to, range.as_str().map(String::from), false));
                }
            }
        }
    }
    for (f, t, r, d) in edges {
        g.edge(f, t, r.as_deref(), d);
    }
    g
}

/// `uv.lock`: workspace members (`editable`, `virtual`, `directory` sources) are the projects; their
/// `dev-dependencies` and their own extras (`optional-dependencies`) are dev, as the upgrade classifier reads a
/// `pyproject.toml` (`workarounds::declarations`), and `package.metadata.requires-dist` gives the declared specifiers.
/// A registry package's extras stay as its other dependencies: something already asked for them.
pub fn uv_lock(text: &str, lock_dir: &str, file: &str) -> Graph {
    let mut g = Graph::new(file, "PyPI");
    let Ok(doc) = text.parse::<toml::Table>() else { return g };
    let pkgs = doc.get("package").and_then(|p| p.as_array()).cloned().unwrap_or_default();
    let s = |v: &toml::Value, k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let mut by_name: BTreeMap<String, Vec<(String, usize)>> = BTreeMap::new();
    let mut ids = vec![];
    let mut own = vec![];
    for p in &pkgs {
        let (name, ver) = (crate::pypi::normalize(&s(p, "name")), s(p, "version"));
        let src = p.get("source");
        let local = ["editable", "virtual", "directory"].iter().find_map(|k| src.and_then(|s| s.get(*k)).and_then(|d| d.as_str()));
        let i = match local {
            Some(d) => g.local(&join_dir(lock_dir, d)),
            None => {
                let i = g.node(&format!("uv:{name}@{ver}"), &name, &ver);
                // An index's URL, else git, a URL or a path.
                g.saw(i, src.and_then(|s| s.get("registry")).and_then(|r| r.as_str()).map_or(Seen::Elsewhere, Seen::pypi_url));
                i
            }
        };
        by_name.entry(name).or_default().push((ver, i));
        ids.push(i);
        own.push(local.is_some());
    }
    for ((p, &from), &own) in pkgs.iter().zip(&ids).zip(&own) {
        let mut specs: BTreeMap<String, String> = BTreeMap::new();
        let meta = p.get("metadata");
        for r in meta.and_then(|m| m.get("requires-dist")).and_then(|r| r.as_array()).into_iter().flatten().chain(
            meta.and_then(|m| m.get("requires-dev")).and_then(|r| r.as_table()).into_iter().flat_map(|t| t.values()).filter_map(|v| v.as_array()).flatten(),
        ) {
            if let Some(sp) = r.get("specifier").and_then(|x| x.as_str()) {
                specs.insert(crate::pypi::normalize(&s(r, "name")), sp.to_string());
            }
        }
        let lists: Vec<(&toml::Value, bool)> = p
            .get("dependencies")
            .into_iter()
            .map(|d| (d, false))
            .chain(p.get("optional-dependencies").and_then(|t| t.as_table()).into_iter().flat_map(|t| t.values()).map(|d| (d, own)))
            .chain(p.get("dev-dependencies").and_then(|t| t.as_table()).into_iter().flat_map(|t| t.values()).map(|d| (d, true)))
            .collect();
        for (list, dev) in lists {
            for d in list.as_array().into_iter().flatten() {
                let n = crate::pypi::normalize(&s(d, "name"));
                let want = s(d, "version");
                let Some(cands) = by_name.get(&n) else { continue };
                let to = cands.iter().find(|(v, _)| want.is_empty() || *v == want).map(|c| c.1);
                if let Some(to) = to {
                    g.edge(from, to, specs.get(&n).map(String::as_str), dev);
                }
            }
        }
    }
    g
}

/// The requirement name and specifier of a PEP 508 string (`requests[socks]>=2.31; python_version>"3.8"`).
fn pep508(req: &str) -> (String, String) {
    let req = req.split(';').next().unwrap_or("");
    let end = req.find(|c: char| !(c.is_ascii_alphanumeric() || "-_.".contains(c))).unwrap_or(req.len());
    let rest = req[end..].trim();
    let rest = if rest.starts_with('[') { rest.split_once(']').map(|(_, r)| r).unwrap_or("") } else { rest };
    (crate::pypi::normalize(&req[..end]), rest.trim().trim_matches(['(', ')']).to_string())
}

/// A `pyproject.toml`'s direct requirements, `(name, specifier, dev)`: PEP 621 dependencies, extras (dev, as the
/// upgrade classifier reads them), PEP 735 groups (dev), Poetry's main dependencies and groups (dev).
fn pyproject_roots(doc: &toml::Table) -> Vec<(String, String, bool)> {
    let mut out = vec![];
    let project = doc.get("project");
    for r in project.and_then(|p| p.get("dependencies")).and_then(|d| d.as_array()).into_iter().flatten() {
        let (n, s) = pep508(r.as_str().unwrap_or(""));
        out.push((n, s, false));
    }
    for list in project.and_then(|p| p.get("optional-dependencies")).and_then(|d| d.as_table()).into_iter().flat_map(|t| t.values()) {
        for r in list.as_array().into_iter().flatten() {
            let (n, s) = pep508(r.as_str().unwrap_or(""));
            out.push((n, s, true));
        }
    }
    for list in doc.get("dependency-groups").and_then(|d| d.as_table()).into_iter().flat_map(|t| t.values()) {
        for r in list.as_array().into_iter().flatten().filter_map(|r| r.as_str()) {
            let (n, s) = pep508(r);
            out.push((n, s, true));
        }
    }
    let poetry = doc.get("tool").and_then(|t| t.get("poetry"));
    let mut table = |t: Option<&toml::Value>, dev: bool| {
        for (n, v) in t.and_then(|t| t.as_table()).into_iter().flatten() {
            if n != "python" {
                let s = v.as_str().map(String::from).or_else(|| v.get("version").and_then(|x| x.as_str()).map(String::from)).unwrap_or_default();
                out.push((crate::pypi::normalize(n), s, dev));
            }
        }
    };
    table(poetry.and_then(|p| p.get("dependencies")), false);
    table(poetry.and_then(|p| p.get("dev-dependencies")), true);
    for (gname, grp) in poetry.and_then(|p| p.get("group")).and_then(|g| g.as_table()).into_iter().flatten() {
        table(grp.get("dependencies"), gname != "main");
    }
    out
}

/// `poetry.lock` with the `pyproject.toml` beside it for the project's own requirements.
pub fn poetry_lock(text: &str, pyproject: &str, lock_dir: &str, file: &str) -> Graph {
    let mut g = Graph::new(file, "PyPI");
    let Ok(doc) = text.parse::<toml::Table>() else { return g };
    let pkgs = doc.get("package").and_then(|p| p.as_array()).cloned().unwrap_or_default();
    let mut by_name: BTreeMap<String, usize> = BTreeMap::new();
    let mut ids = vec![];
    for p in &pkgs {
        let name = crate::pypi::normalize(p.get("name").and_then(|x| x.as_str()).unwrap_or(""));
        let ver = p.get("version").and_then(|x| x.as_str()).unwrap_or("");
        let i = g.node(&format!("poetry:{name}@{ver}"), &name, ver);
        // No `[package.source]` is PyPI; one is git, a file, a directory or another index.
        g.saw(i, match p.get("source") {
            None => Seen::Public,
            Some(s) => s.get("url").and_then(|u| u.as_str()).filter(|_| s.get("type").and_then(|t| t.as_str()).is_none_or(|t| t == "legacy")).map_or(Seen::Elsewhere, Seen::pypi_url),
        });
        by_name.entry(name).or_insert(i);
        ids.push(i);
    }
    for (p, &from) in pkgs.iter().zip(&ids) {
        for (n, v) in p.get("dependencies").and_then(|d| d.as_table()).into_iter().flatten() {
            let spec = v.as_str().map(String::from).or_else(|| v.get("version").and_then(|x| x.as_str()).map(String::from));
            if let Some(&to) = by_name.get(&crate::pypi::normalize(n)) {
                g.edge(from, to, spec.as_deref(), false);
            }
        }
    }
    if let Ok(pp) = pyproject.parse::<toml::Table>() {
        let from = g.local(lock_dir);
        for (n, s, dev) in pyproject_roots(&pp) {
            if let Some(&to) = by_name.get(&n) {
                g.edge(from, to, Some(&s).filter(|s| !s.is_empty()).map(String::as_str), dev);
            }
        }
    }
    g
}

/// `Pipfile.lock`: no graph, every entry direct (`default` runtime, `develop` dev).
pub fn pipfile_lock(text: &str, lock_dir: &str, file: &str) -> Graph {
    let mut g = Graph::new(file, "PyPI");
    let Ok(v) = serde_json::from_str::<Value>(text) else { return g };
    let sources: BTreeMap<&str, &str> =
        v.pointer("/_meta/sources").and_then(Value::as_array).into_iter().flatten().filter_map(|s| Some((s.get("name")?.as_str()?, s.get("url")?.as_str()?))).collect();
    let from = g.local(lock_dir);
    for (sec, dev) in [("default", false), ("develop", true)] {
        for (n, m) in v.get(sec).and_then(Value::as_object).into_iter().flatten() {
            let Some(ver) = m.get("version").and_then(Value::as_str) else { continue };
            let (name, ver) = (crate::pypi::normalize(n), ver.trim_start_matches("==").to_string());
            let to = g.node(&format!("pipfile:{name}@{ver}"), &name, &ver);
            if let Some(i) = m.get("index").and_then(Value::as_str) {
                g.saw(to, sources.get(i).map_or(if i == "pypi" { Seen::Public } else { Seen::Elsewhere }, |u| Seen::pypi_url(u)));
            }
            g.edge(from, to, m.get("version").and_then(Value::as_str), dev);
        }
    }
    g
}

fn cargo_id_key(id: &crate::cargo::CargoPackageId) -> String {
    let source = id.source.as_deref().unwrap_or("");
    format!("cargo:{}:{}:{}:{}:{}:{}", id.name.len(), id.name, id.version, source.len(), source, id.source.is_some())
}

fn cargo_manifest_is_fixture(manifest: &crate::cargo::CargoManifest) -> bool {
    !matches!(crate::usage::path_role(&manifest.path), crate::usage::Role::App | crate::usage::Role::Tooling)
}

/// Build one source-aware advisory graph for the exact lockfile assigned by Cargo workspace detection.
/// All Cargo parsing and membership decisions come from `cargo::CargoInventory`.
fn cargo_graph(file: &str, inventory: &crate::cargo::CargoInventory, st: &Stack) -> Option<Graph> {
    let lock = inventory.lockfiles.get(file)?;
    let members: Vec<&crate::cargo::CargoManifest> = inventory.manifests.values()
        .filter(|m| m.lockfile.as_deref() == Some(file) && m.package.is_some())
        .collect();
    let mut g = Graph::new(file, "crates.io");
    let mut root_by_dir = BTreeMap::new();
    for manifest in &members {
        let package = manifest.package.as_ref().expect("filtered package member");
        let runtime_root = matches!(package.kind, crate::stack::Kind::Application | crate::stack::Kind::Library)
            && crate::usage::path_role(&manifest.path) == crate::usage::Role::App;
        root_by_dir.insert(manifest.dir.clone(), g.cargo_local(&manifest.dir, package.kind, runtime_root));
    }

    // A lockfile's source-less workspace package records map to their own member roots only when identity is unique.
    let mut local_ids: BTreeMap<String, usize> = BTreeMap::new();
    let mut lock_record_by_member: BTreeMap<String, &crate::cargo::CargoLockPackage> = BTreeMap::new();
    let mut local_ambiguous = BTreeSet::new();
    for record in &lock.packages {
        if record.id.source.is_some() { continue; }
        let candidates: Vec<&crate::cargo::CargoManifest> = members.iter().copied().filter(|m| {
            m.package.as_ref().is_some_and(|p| p.name == record.id.name && p.version.as_ref().is_none_or(|v| v == &record.id.version))
        }).collect();
        if candidates.len() == 1 {
            let dir = &candidates[0].dir;
            if let Some(&root) = root_by_dir.get(dir) {
                local_ids.insert(cargo_id_key(&record.id), root);
                lock_record_by_member.insert(dir.clone(), record);
            }
        } else if candidates.len() > 1 {
            local_ambiguous.insert(cargo_id_key(&record.id));
        }
    }

    let mut package_nodes: BTreeMap<String, usize> = BTreeMap::new();
    for record in &lock.packages {
        let key = cargo_id_key(&record.id);
        if local_ambiguous.contains(&key) { continue; }
        let i = if let Some(&root) = local_ids.get(&key) {
            root
        } else {
            let i = g.node(&key, &record.id.name, &record.id.version.to_string());
            // A source-less lock record that is not a discovered workspace member is a path/unknown source,
            // not positive evidence that a versioned manifest requirement came from crates.io.
            let seen = if record.id.source.is_none() {
                crate::privacy::Seen::Elsewhere
            } else {
                crate::privacy::Seen::cargo_lockfile_source(record.id.source.as_deref())
            };
            g.saw(i, seen);
            i
        };
        package_nodes.insert(key, i);
    }

    // Cargo.lock edges have no dependency-kind evidence. Local lock edges are not declarations: only effective
    // member-manifest dependencies establish directness.
    for record in &lock.packages {
        let Some(&from) = package_nodes.get(&cargo_id_key(&record.id)) else { continue };
        if g.nodes[from].local.is_some() { continue; }
        for dependency in &record.dependencies {
            let Some(version) = dependency.version.as_ref() else { continue };
            let mut candidates = lock.packages.iter().filter(|candidate| {
                candidate.id.name == dependency.name && &candidate.id.version == version && candidate.id.source == dependency.source
            });
            let Some(target_record) = candidates.next() else { continue };
            if candidates.next().is_some() { continue; }
            let Some(&to) = package_nodes.get(&cargo_id_key(&target_record.id)) else { continue; };
            g.cargo_edge(from, to, None, DependencyKind::Unknown, false, None);
        }
    }

    // Declarations retain actual package identity, directness, Cargo kind, requirement, optionality, and target.
    // Resolutions are source-aware IDs from the shared parser; unresolved declarations add no guessed edge.
    for declaration in inventory.declarations.iter().filter(|d| root_by_dir.contains_key(&d.manifest_dir)) {
        let Some(resolved) = declaration.resolved.as_ref() else { continue; };
        let Some(root_record) = lock_record_by_member.get(&declaration.manifest_dir) else { continue; };
        // Do not accept a requirement-based fallback as a graph edge: the member lock record must establish this exact ID.
        if !root_record.dependencies.iter().any(|edge| {
            edge.name == resolved.name && edge.version.as_ref() == Some(&resolved.version) && edge.source == resolved.source
        }) { continue; }
        let Some(&from) = root_by_dir.get(&declaration.manifest_dir) else { continue; };
        let Some(&to) = package_nodes.get(&cargo_id_key(resolved)) else { continue; };
        g.saw(to, crate::privacy::Seen::cargo_manifest_source(declaration.privacy_declaration.as_ref()));
        let kind = match declaration.kind {
            crate::cargo::CargoDependencyKind::Normal => DependencyKind::Runtime,
            crate::cargo::CargoDependencyKind::Development => DependencyKind::Development,
            crate::cargo::CargoDependencyKind::Build => DependencyKind::Build,
        };
        g.cargo_edge(from, to, declaration.requirement.as_deref(), kind,
            declaration.optional || declaration.target.is_some(), declaration.target.as_deref());
    }

    // Apply fixture-specific privacy only where a package is reachable exclusively from fixture members.
    let mut from_app = vec![false; g.nodes.len()];
    let mut from_fixture = vec![false; g.nodes.len()];
    for manifest in &members {
        let Some(&root) = root_by_dir.get(&manifest.dir) else { continue; };
        let seen = if cargo_manifest_is_fixture(manifest) { &mut from_fixture } else { &mut from_app };
        let mut queue = VecDeque::from([root]);
        seen[root] = true;
        while let Some(i) = queue.pop_front() {
            for edge in &g.nodes[i].edges {
                if !seen[edge.to] { seen[edge.to] = true; queue.push_back(edge.to); }
            }
        }
    }
    let has_app_member = members.iter().any(|m| !cargo_manifest_is_fixture(m));
    for (i, node) in g.nodes.iter_mut().enumerate() {
        if node.local.is_some() { continue; }
        let fixture_only = (from_fixture[i] && !from_app[i]) || (!from_fixture[i] && !from_app[i] && !has_app_member);
        let purl = util::cargo_purl(&node.name);
        if !st.registries.may_name_cargo(&purl, node.seen)
            || (fixture_only && !st.fixture_registries.may_name_cargo(&purl, node.seen))
        { node.private = true; }
    }
    Some(g)
}

const PY_LOCKS: &[&str] = &["uv.lock", "poetry.lock", "Pipfile.lock"];

/// Every lockfile the stack's manifests read their versions from, as a graph.
pub fn graphs(root: &Path, st: &Stack) -> Vec<Graph> {
    let mut files: BTreeSet<String> = BTreeSet::new();
    let mut cargo_graphs = Vec::new();
    for file in st.cargo.lockfiles.keys() {
        if let Some(graph) = cargo_graph(file, &st.cargo, st) {
            cargo_graphs.push(graph);
        }
    }
    for p in &st.packages {
        let Some(l) = &p.lockfile else { continue };
        if l.contains('/') || !PY_LOCKS.contains(&l.as_str()) {
            files.insert(l.trim_start_matches("./").to_string());
            continue;
        }
        // PyPI packages name the lockfile only: the nearest one at or above the manifest.
        let mut d = join_dir(&p.dir, "");
        loop {
            let rel = if d == "." { l.clone() } else { format!("{d}/{l}") };
            if root.join(&rel).is_file() {
                files.insert(rel);
                break;
            }
            if d == "." {
                break;
            }
            d = join_dir(&d, "..");
        }
    }
    let mut out = cargo_graphs;
    for f in files {
        let Ok(text) = std::fs::read_to_string(root.join(&f)) else { continue };
        let (dir, base) = match f.rsplit_once('/') {
            Some((d, b)) => (d.to_string(), b),
            None => (".".to_string(), f.as_str()),
        };
        let g = match base {
            "package-lock.json" | "npm-shrinkwrap.json" => npm_lock(&text, &dir, &f),
            "pnpm-lock.yaml" => pnpm_lock(&text, &dir, &f),
            "bun.lock" => bun_lock(&text, &dir, &f),
            "yarn.lock" => {
                let manifests: Vec<(String, Value)> = st
                    .packages
                    .iter()
                    .filter(|p| p.lockfile.as_deref() == Some(f.as_str()))
                    .filter_map(|p| Some((p.dir.clone(), serde_json::from_str(&std::fs::read_to_string(root.join(&p.dir).join("package.json")).ok()?).ok()?)))
                    .collect();
                yarn_lock(&text, &f, &manifests)
            }
            "uv.lock" => uv_lock(&text, &dir, &f),
            "poetry.lock" => poetry_lock(&text, &std::fs::read_to_string(root.join(&dir).join("pyproject.toml")).unwrap_or_default(), &dir, &f),
            "Pipfile.lock" => pipfile_lock(&text, &dir, &f),
            _ => continue,
        };
        out.push(g);
    }
    // Names of the repository's own packages, direct dependencies kept private, and packages a lockfile or the
    // registry configuration places on a private registry (`privacy`: a configuration wins over a public lockfile URL)
    // are never sent.
    let own: BTreeSet<String> = st.packages.iter().filter_map(|p| p.own.as_deref()).filter_map(util::purl_name).collect();
    let libraries: BTreeSet<String> = st.packages.iter().filter(|p| p.kind == crate::stack::Kind::Library).map(|p| join_dir(&p.dir, "")).collect();
    for g in &mut out {
        // Cargo has source-aware nodes and its own Cargo-specific privacy decision in `cargo_graph`.
        if g.eco == "crates.io" {
            continue;
        }
        for n in &mut g.nodes {
            n.published = n.local.as_deref().is_some_and(|d| libraries.contains(&join_dir(d, "")));
        }
        // A test, example or fixture lockfile: its directory's own configuration applies too.
        let fixture = !matches!(crate::usage::path_role(&g.file), crate::usage::Role::App | crate::usage::Role::Tooling);
        for n in &mut g.nodes {
            let purl = if g.eco == "PyPI" { crate::pypi::purl(&n.name) } else { util::npm_purl(&n.name) };
            // A dependency the stack read as public (a lockfile fetched it from a registry) is no package of this
            // repository's own, even when a manifest here shares its name.
            if (own.contains(&n.name) && !st.deps.get(&purl).is_some_and(|d| d.public_candidate))
                // A CI pin (`pinned`) says nothing of a package the lockfile holds too: the lockfile says where it is from.
                || st.deps.get(&purl).is_some_and(|d| !d.public_candidate && !d.pinned)
                || !st.registries.may_name(&purl, n.seen)
                || (fixture && !st.fixture_registries.may_name(&purl, n.seen))
            {
                n.private = true;
            }
        }
    }
    out
}

// ------------------------------------------------------------------------------------------------------ advisories

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Severity {
    Unrated,
    Low,
    Moderate,
    High,
    Critical,
}

impl Severity {
    fn parse(s: &str) -> Severity {
        match s.to_ascii_uppercase().as_str() {
            "CRITICAL" => Severity::Critical,
            "HIGH" => Severity::High,
            "MODERATE" | "MEDIUM" => Severity::Moderate,
            "LOW" => Severity::Low,
            _ => Severity::Unrated,
        }
    }
    pub fn word(self) -> &'static str {
        match self {
            Severity::Critical => "critical",
            Severity::High => "high",
            Severity::Moderate => "moderate",
            Severity::Low => "low",
            Severity::Unrated => "unrated",
        }
    }
}

/// Release spans, each a list of (kind, version) events.
pub type Spans = Vec<Vec<(String, String)>>;

/// What one OSV record says, kept per id at its `modified` time.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Doc {
    pub modified: String,
    #[serde(default)]
    pub published: String,
    #[serde(default)]
    pub summary: String,
    pub severity: Option<Severity>,
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Per affected package (ecosystem, name): the versions its ranges name as fixed.
    #[serde(default)]
    pub fixed: Vec<(String, String, Vec<String>)>,
    #[serde(default)]
    pub withdrawn: bool,
    /// The versions the record's prose says patch or fix it ("This is patched in version 0.2.118 and 1.0.0-rc.33"):
    /// a range that spans release lines (`introduced 0`, `last_affected 1.0.0-rc.32`) can name no fix for the
    /// installed line in its events while the text does (`stated_fixes`).
    #[serde(default)]
    pub stated_fixed: Vec<String>,
    /// Per affected package (ecosystem, name) whose ranges are all `GIT` (a CVE record converted from the CVE list
    /// names commits, not releases): the release events each range's extracted events name, as (kind, version). No
    /// version range says which releases it affects, so the installed one counts only inside one of these spans.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub git_only: Vec<(String, String, Spans)>,
    /// `DOC_SCHEMA` when read: a cached record read before a field was added is fetched again.
    #[serde(default)]
    pub schema: u8,
}

/// The `Doc` fields' version: bumped when a field is added, so cached records are read again once.
const DOC_SCHEMA: u8 = 3;

/// The versions a record's details text names in a sentence saying the issue is patched or fixed, in order.
fn stated_fixed(details: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    // Sentences end at a period followed by a space or newline; versions keep their own periods.
    let mut rest = details;
    while !rest.is_empty() {
        let end = rest.find(". ").or_else(|| rest.find(".\n")).or_else(|| rest.find('\n')).map_or(rest.len(), |i| i + 1);
        let sentence = &rest[..end];
        rest = &rest[end..];
        let lower = sentence.to_ascii_lowercase();
        let fix_sentence = lower.contains("patched") || lower.contains("fixed in") || lower.contains("fixed version") || lower.contains("upgrade to");
        let words: Vec<&str> = sentence.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '(' | ')' | '`' | '\'' | '"')).filter(|w| !w.is_empty()).collect();
        for (k, word) in words.iter().enumerate() {
            let w = word.trim_end_matches('.').trim_start_matches(['v', 'V']);
            let numeric = w.split('.').count() >= 2 && w.starts_with(|c: char| c.is_ascii_digit());
            // "lib0 before 0.2.119", "versions prior to 2.1.0": the CVE list's phrasing for the first fixed release.
            let before = k >= 1 && words[k - 1].eq_ignore_ascii_case("before") || k >= 2 && words[k - 2].eq_ignore_ascii_case("prior") && words[k - 1].eq_ignore_ascii_case("to");
            if numeric && (fix_sentence || before) && !out.iter().any(|x| x == w) {
                out.push(w.to_string());
            }
        }
    }
    out
}

/// The parts of an OSV record used here.
pub fn read_osv(v: &Value) -> Doc {
    let s = |p: &str| v.pointer(p).and_then(Value::as_str).unwrap_or("").to_string();
    let id = s("/id");
    // The rating the database gives, else the CVSS base score of the record's vector (a CVE record OSV converted from
    // the CVE list rates nothing else).
    let mut sev = v.pointer("/database_specific/severity").and_then(Value::as_str).map(Severity::parse).filter(|s| *s != Severity::Unrated).or_else(|| {
        v.get("severity").and_then(Value::as_array).into_iter().flatten().filter_map(|s| s.get("score")?.as_str()).find_map(cvss_severity)
    });
    if id.starts_with("MAL-") {
        sev = Some(Severity::Critical); // malicious code in the installed version
    }
    let mut git_only = vec![];
    let fixed = v
        .get("affected")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|a| {
            // An entry with no package (a CVE record's `GIT` ranges): the versions the record's extracted events name
            // as fixed, not commits. It is the repository's own release numbering.
            if a.get("package").is_none() {
                let mut f: Vec<String> = vec![];
                for r in a.get("ranges").and_then(Value::as_array).into_iter().flatten() {
                    let spans = extracted_spans(r);
                    f.extend(spans.iter().flatten().filter(|(k, _)| k == "fixed").map(|(_, v)| v.clone()));
                    // Per repository: the record can name several (sirv's range beside vite's in a vite advisory).
                    if let Some(repo) = r.get("repo").and_then(Value::as_str) {
                        git_only.push((String::new(), repo_key(repo), spans));
                    }
                }
                return (String::new(), String::new(), f);
            }
            let p = |k: &str| a.pointer(&format!("/package/{k}")).and_then(Value::as_str).unwrap_or("").to_string();
            let ranges: Vec<&Value> = a.get("ranges").and_then(Value::as_array).into_iter().flatten().collect();
            // Only `GIT` ranges (and no version list): their events are commits. The release events extracted from
            // them, per range, are what says which versions it affects and which fix it.
            let versions = a.get("versions").and_then(Value::as_array).is_some_and(|v| !v.is_empty());
            // An explicit version list says which releases it affects: the spans then only name the fixes.
            if !ranges.is_empty() && ranges.iter().all(|r| r.get("type").and_then(Value::as_str) == Some("GIT")) {
                let spans: Spans = ranges.iter().flat_map(|r| extracted_spans(r)).collect();
                let f = spans.iter().flatten().filter(|(k, _)| k == "fixed").map(|(_, v)| v.clone()).collect();
                if !versions {
                    git_only.push((p("ecosystem"), p("name"), spans));
                }
                return (p("ecosystem"), p("name"), f);
            }
            let f: Vec<String> = ranges
                .iter()
                .filter(|r| r.get("type").and_then(Value::as_str) != Some("GIT"))
                .flat_map(|r| r.get("events").and_then(Value::as_array).into_iter().flatten())
                .filter_map(|e| e.get("fixed").and_then(Value::as_str).map(String::from))
                .collect();
            (p("ecosystem"), p("name"), f)
        })
        .collect();
    Doc {
        modified: s("/modified"),
        published: s("/published"),
        summary: util::one_line(&s("/summary"), 160),
        severity: sev.filter(|s| *s != Severity::Unrated),
        aliases: v.get("aliases").and_then(Value::as_array).into_iter().flatten().filter_map(|a| a.as_str().map(String::from)).collect(),
        fixed,
        withdrawn: v.get("withdrawn").is_some(),
        stated_fixed: stated_fixed(&s("/details")),
        git_only,
        schema: DOC_SCHEMA,
    }
}

/// The release spans a `GIT` range's extracted events give, as (kind, version) events: OSV writes them either as one
/// flat list of events or as items each holding a `range` of events; commit hashes are left out.
fn extracted_spans(r: &Value) -> Spans {
    let event = |e: &Value| -> Option<(String, String)> {
        let (k, v) = e.as_object()?.iter().find(|(k, _)| matches!(k.as_str(), "introduced" | "fixed" | "last_affected" | "limit"))?;
        let v = v.as_str()?;
        (v == "0" || v.starts_with(|c: char| c.is_ascii_digit()) || v.starts_with(['v', 'V'])).then(|| (k.clone(), v.trim_start_matches(['v', 'V']).to_string()))
            .filter(|(_, v)| v == "0" || v.contains('.'))
    };
    let mut flat = vec![];
    let mut out = vec![];
    for e in r.pointer("/database_specific/extracted_events").and_then(Value::as_array).into_iter().flatten() {
        match e.get("range").and_then(Value::as_array) {
            Some(evs) => out.push(evs.iter().filter_map(event).collect::<Vec<_>>()),
            None => flat.extend(event(e)),
        }
    }
    out.push(flat);
    out.retain(|s| s.iter().any(|(k, _)| k == "introduced" || k == "fixed"));
    out
}

/// A repository URL's `owner/name`, lowercased: how a record's range and a package's source repository are compared.
pub(crate) fn repo_key(url: &str) -> String {
    let u = url.trim().trim_end_matches('/').trim_end_matches(".git").to_ascii_lowercase();
    let segs: Vec<&str> = u.rsplit(['/', ':']).take(2).collect();
    segs.iter().rev().copied().collect::<Vec<_>>().join("/")
}

/// Whether `v` falls inside one of a `GIT`-only entry's extracted release spans: per span, the events in version
/// order, the last one at or below `v` an `introduced` (or a `last_affected` at `v` itself).
fn in_git_spans(eco: &str, v: &Version, spans: &[Vec<(String, String)>]) -> bool {
    spans.iter().any(|span| {
        let mut evs: Vec<(Version, &str)> = span
            .iter()
            .filter_map(|(k, x)| Some((if x == "0" { parse_ver(eco, "0.0.0")? } else { parse_ver(eco, x)? }, k.as_str())))
            .collect();
        evs.sort_by(|a, b| a.0.cmp(&b.0));
        let mut affected = false;
        for (at, kind) in &evs {
            if at > v {
                break;
            }
            affected = match *kind {
                "introduced" => true,
                "last_affected" => at == v,
                _ => false,
            };
        }
        affected
    })
}

/// The qualitative rating of a CVSS v3.x base vector (FIRST's base-score formula: none, low < 4, medium < 7, high < 9,
/// critical). A v4.0 vector is read through its v3 counterparts (`AT` and the subsequent-system impacts aside, scope
/// changed when a subsequent system takes a high impact): an approximation that only places the advisory in a rating.
pub fn cvss_severity(vector: &str) -> Option<Severity> {
    let m: BTreeMap<&str, &str> = vector.split('/').filter_map(|p| p.split_once(':')).collect();
    let v4 = vector.starts_with("CVSS:4");
    if !v4 && !vector.starts_with("CVSS:3") {
        return None;
    }
    let cia = |k3: &str, k4: &str| -> Option<f64> {
        Some(match *m.get(if v4 { k4 } else { k3 })? {
            "H" => 0.56,
            "L" => 0.22,
            "N" => 0.0,
            _ => return None,
        })
    };
    let (c, i, a) = (cia("C", "VC")?, cia("I", "VI")?, cia("A", "VA")?);
    let changed = if v4 { ["SC", "SI", "SA"].iter().any(|k| m.get(k) == Some(&"H")) } else { m.get("S") == Some(&"C") };
    let av = match *m.get("AV")? { "N" => 0.85, "A" => 0.62, "L" => 0.55, "P" => 0.2, _ => return None };
    let ac = match *m.get("AC")? { "L" => 0.77, "H" => 0.44, _ => return None };
    let pr = match (*m.get("PR")?, changed) { ("N", _) => 0.85, ("L", false) => 0.62, ("L", true) => 0.68, ("H", false) => 0.27, ("H", true) => 0.5, _ => return None };
    let ui = match *m.get("UI")? { "N" => 0.85, "R" | "P" | "A" => 0.62, _ => return None };
    let iss = 1.0 - (1.0 - c) * (1.0 - i) * (1.0 - a);
    let impact = if changed { 7.52 * (iss - 0.029) - 3.25 * (iss - 0.02).powi(15) } else { 6.42 * iss };
    if impact <= 0.0 {
        return Some(Severity::Low);
    }
    let exploit = 8.22 * av * ac * pr * ui;
    let raw = if changed { (1.08 * (impact + exploit)).min(10.0) } else { (impact + exploit).min(10.0) };
    let score = (raw * 10.0 - 1e-9).ceil() / 10.0;
    Some(if score >= 9.0 { Severity::Critical } else if score >= 7.0 { Severity::High } else if score >= 4.0 { Severity::Moderate } else { Severity::Low })
}

fn parse_ver(eco: &str, v: &str) -> Option<Version> {
    if eco == "crates.io" {
        Version::parse(v).ok()
    } else if eco == "PyPI" {
        crate::pypi::parse_version(v)
    } else {
        util::parse_version(v)
    }
}

fn cargo_satisfies(version: &Version, requirement: &str) -> Option<bool> {
    let req = semver::VersionReq::parse(requirement).ok()?;
    Some(req.matches(version))
}

fn admits(eco: &str, v: &Version, range: &str) -> Option<bool> {
    let r = range.trim();
    if eco == "crates.io" {
        cargo_satisfies(v, r)
    } else if r.is_empty() || r == "*" {
        Some(true)
    } else if eco == "PyPI" {
        crate::pypi::spec_satisfies(v, r)
    } else {
        util::npm_satisfies(v, r)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    pub name: String,
    pub version: String,
    pub severity: Severity,
    pub summary: String,
    pub fix: Option<String>,
    /// Why it is shown: one phrase per condition that holds.
    pub why: Vec<String>,
    /// The direct dependencies that pull it in (`name version`, runtime ones first), or empty when it is one.
    pub via: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub checked: u64,
    /// Package versions queried, and (package version, advisory) matches before and after the filter.
    pub queried: usize,
    pub raw: usize,
    pub items: Vec<Item>,
    /// Direct dependencies (`name version`) nothing in the code or configuration names and no package requires
    /// (`removable`): removing one clears every advisory listed under it alone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unused: Vec<String>,
}

/// Applies the conditions to the matches: `matches` per (ecosystem, name, version) the advisory ids OSV returned,
/// `docs` per id. `overrides` gives the root override
/// values a lockfile applies to a package name at the installed version (a range-scoped one, `zod@^4`, only to
/// versions its range admits). `today` in days since the epoch.
pub fn evaluate(
    gs: &[Graph],
    matches: &BTreeMap<(String, String, String), Vec<String>>,
    docs: &BTreeMap<String, Doc>,
    overrides: impl Fn(&Graph, &str, &Version) -> Vec<(String, &'static str)>,
    today: i64,
) -> (usize, Vec<Item>) {
    let refs: Vec<&Graph> = gs.iter().collect();
    evaluate_refs(&refs, matches, docs, overrides, today)
}

fn evaluate_refs(
    gs: &[&Graph],
    matches: &BTreeMap<(String, String, String), Vec<String>>,
    docs: &BTreeMap<String, Doc>,
    overrides: impl Fn(&Graph, &str, &Version) -> Vec<(String, &'static str)>,
    today: i64,
) -> (usize, Vec<Item>) {
    let mut raw = 0;
    let mut items: BTreeMap<(String, String, String, String), Item> = BTreeMap::new();
    for &g in gs {
        let n = g.nodes.len();
        let cargo = g.eco == "crates.io";
        let mut parents: Vec<Vec<(usize, &Edge)>> = vec![vec![]; n];
        let mut direct = vec![false; n];
        let mut direct_runtime = vec![false; n];
        let mut direct_possible_runtime = vec![false; n];
        for (i, nd) in g.nodes.iter().enumerate() {
            for e in &nd.edges {
                parents[e.to].push((i, e));
                if nd.local.is_some() && g.nodes[e.to].local.is_none() {
                    direct[e.to] = true;
                    if cargo && nd.cargo_runtime_root && e.kind == DependencyKind::Runtime {
                        direct_possible_runtime[e.to] = true;
                        if !e.conditional && e.target.is_none() {
                            direct_runtime[e.to] = true;
                        }
                    }
                }
            }
        }
        // Cargo runtime roots are actual package members in application-role paths. Proven runtime follows only
        // unconditional normal manifest edges; possible runtime also follows conditional normal and unknown lockfile
        // edges so serious advisories are surfaced without claiming those dependencies are definitely active. Other
        // ecosystems retain their existing package.json-based root and non-dev-edge behavior.
        let runtime = {
            let mut seen = vec![false; n];
            let app = |d: &str| crate::usage::path_role(&if d == "." { "package.json".to_string() } else { format!("{d}/package.json") }) == crate::usage::Role::App;
            let mut q: VecDeque<usize> = (0..n).filter(|&i| {
                if cargo {
                    g.nodes[i].local.is_some() && g.nodes[i].cargo_runtime_root
                } else {
                    g.nodes[i].local.as_deref().is_some_and(app)
                }
            }).collect();
            for &i in &q { seen[i] = true; }
            while let Some(i) = q.pop_front() {
                for e in g.nodes[i].edges.iter().filter(|e| {
                    if cargo { e.kind == DependencyKind::Runtime && !e.conditional && e.target.is_none() } else { !e.dev }
                }) {
                    if !seen[e.to] { seen[e.to] = true; q.push_back(e.to); }
                }
            }
            seen
        };
        let possible_runtime = if cargo {
            let mut seen = vec![false; n];
            let mut q: VecDeque<usize> = (0..n)
                .filter(|&i| g.nodes[i].local.is_some() && g.nodes[i].cargo_runtime_root)
                .collect();
            for &i in &q { seen[i] = true; }
            while let Some(i) = q.pop_front() {
                for e in g.nodes[i].edges.iter().filter(|e| {
                    matches!(e.kind, DependencyKind::Runtime | DependencyKind::Unknown)
                }) {
                    if !seen[e.to] { seen[e.to] = true; q.push_back(e.to); }
                }
            }
            seen
        } else {
            runtime.clone()
        };
        for (i, nd) in g.nodes.iter().enumerate() {
            if nd.local.is_some() || (cargo && nd.private) {
                continue;
            }
            let Some(ids) = matches.get(&(g.eco.to_string(), nd.name.clone(), nd.version.clone())) else { continue };
            let Some(installed) = parse_ver(g.eco, &nd.version) else { continue };
            // Aliases of one another (a PYSEC record and its GHSA) count once: the GHSA id, the highest severity.
            let mut groups: Vec<(String, Doc)> = vec![];
            for id in ids {
                let Some(d) = docs.get(id).filter(|d| !d.withdrawn) else { continue };
                let same = |gid: &str, gd: &Doc| gd.aliases.iter().any(|a| a == id || d.aliases.contains(a)) || d.aliases.iter().any(|a| a == gid);
                if let Some(k) = groups.iter().position(|(gid, gd)| same(gid, gd)) {
                    let (gid, gd) = &mut groups[k];
                    gd.severity = gd.severity.max(d.severity);
                    if id.starts_with("GHSA-") && !gid.starts_with("GHSA-") {
                        let sev = gd.severity;
                        *gid = id.clone();
                        *gd = Doc { severity: sev, ..d.clone() };
                    }
                } else {
                    groups.push((id.clone(), d.clone()));
                }
            }
            for (id, d) in groups {
                // A record whose every entry for this package has only `GIT` ranges names no release it affects: the
                // installed version counts only inside a span its extracted release events give, never as "every
                // version, no fix" (a CVE record converted from the CVE list, beside the GHSA record with the
                // package's ranges).
                let own_git: Vec<&Spans> = d.git_only.iter().filter(|(e, name, _)| e == g.eco && (if g.eco == "PyPI" { crate::pypi::normalize(name) } else { name.clone() }) == nd.name).map(|(_, _, s)| s).collect();
                let own_any = d.fixed.iter().filter(|(e, name, _)| e == g.eco && (if g.eco == "PyPI" { crate::pypi::normalize(name) } else { name.clone() }) == nd.name).count();
                if !own_git.is_empty() && own_git.len() == own_any && !own_git.iter().any(|s| in_git_spans(g.eco, &installed, s)) {
                    continue;
                }
                raw += 1;
                let sev = d.severity.unwrap_or(Severity::Unrated);
                let high = sev >= Severity::High;
                // Low and unrated never call for action; dev-only below critical never does either.
                if sev < Severity::Moderate
                    || (!runtime[i] && !possible_runtime[i] && sev < Severity::Critical)
                {
                    continue;
                }
                // The record's entry for this package, else (a record with no package entry, matched on the
                // package's source repository) the repository's own versions.
                let own = |e: &String, name: &String| e == g.eco && (if g.eco == "PyPI" { crate::pypi::normalize(name) } else { name.clone() }) == nd.name;
                let git_only = !d.fixed.is_empty() && d.fixed.iter().all(|(e, _, _)| e.is_empty());
                // A package-less record's fixes come from the release spans holding the installed version (the matched
                // repository's), not another repository's or release line's.
                let span_fixes: Vec<Version> = d
                    .git_only
                    .iter()
                    .filter(|(e, _, _)| e.is_empty())
                    .flat_map(|(_, _, s)| s.iter())
                    .filter(|span| in_git_spans(g.eco, &installed, std::slice::from_ref(*span)))
                    .flat_map(|span| span.iter().filter(|(k, _)| k == "fixed").filter_map(|(_, v)| parse_ver(g.eco, v)))
                    .filter(|v| *v > installed)
                    .collect();
                let mut fixes: Vec<Version> = if git_only && !span_fixes.is_empty() {
                    span_fixes
                } else {
                    d.fixed
                        .iter()
                        .filter(|(e, name, _)| own(e, name) || (git_only && e.is_empty()))
                        .flat_map(|(_, _, f)| f.iter().filter_map(|v| parse_ver(g.eco, v)))
                        .filter(|v| *v > installed)
                        .collect()
                };
                // No fix in the ranges' events: the versions the record's text states as patched, on the installed
                // version's release line only (same major; same minor below 1.0), as an upgrade within it clears it.
                if fixes.is_empty() {
                    let line = |v: &Version| if v.major == 0 { (0, v.minor) } else { (v.major, 0) };
                    fixes = d.stated_fixed.iter().filter_map(|v| parse_ver(g.eco, v)).filter(|v| *v > installed && line(v) == line(&installed) && v.pre.is_empty()).collect();
                }
                fixes.sort();
                fixes.dedup();
                let mut why = vec![];
                if high && runtime[i] {
                    why.push(format!("{} at runtime", sev.word()));
                } else if high && cargo && possible_runtime[i] {
                    why.push(format!("{} on a potentially active Cargo dependency", sev.word()));
                }
                let mut blocked = false;
                if fixes.is_empty() {
                    blocked = true;
                    why.push("no fixed version: replace or mitigate".into());
                } else {
                    // The first range or override refusing the lowest fix, when every fix is refused.
                    let ovs = overrides(g, &nd.name, &installed);
                    // Published projects first: their range is the one every installer meets.
                    let mut ps: Vec<&(usize, &Edge)> = parents[i].iter().collect();
                    ps.sort_by_key(|(p, _)| !g.nodes[*p].published);
                    // The requesters whose range holds this copy (a range the installed version is outside of is
                    // superseded), those on the runtime path when the copy is at runtime. A lockfile merges every
                    // requester into one entry and splits it again on an update, so one range refusing a fix blocks
                    // nothing while another admits it (`"ws@npm:^8.11.0, ~8.17.1"`: the direct range moves, a build
                    // tool's stays): the fix is blocked only when all of them refuse it.
                    // Cargo.lock resolves every feature and target, so an optional or target-specific requirement
                    // blocks a fix as any other does: conditionality bears on runtime certainty, not on blocking.
                    let holds = |edge: &Edge| {
                        edge.range.as_deref().is_some_and(|r| admits(g.eco, &installed, r) != Some(false))
                            && (!runtime[i] || if cargo { edge.kind == DependencyKind::Runtime } else { !edge.dev })
                    };
                    let mut requesters: Vec<(usize, &str)> = ps
                        .iter()
                        .filter_map(|entry| {
                            let (p, edge) = **entry;
                            (holds(edge) && (!runtime[i] || runtime[p])).then_some((p, edge.range.as_deref()?))
                        })
                        .collect();
                    if requesters.is_empty() {
                        requesters = ps
                            .iter()
                            .filter_map(|entry| {
                                let (p, edge) = **entry;
                                holds(edge).then_some((p, edge.range.as_deref()?))
                            })
                            .collect();
                    }
                    let refuses = |f: &Version| -> Option<String> {
                        if ovs.is_empty() && !requesters.is_empty() && requesters.iter().all(|(_, r)| admits(g.eco, f, r) == Some(false)) {
                            let (p, r) = requesters[0];
                            let who = &g.nodes[p];
                            return Some(match &who.local {
                                Some(dir) => format!("{} declares {r}", crate::stack::place(dir)),
                                None => format!("{} {} requires {r}", who.name, who.version),
                            });
                        }
                        ovs.iter().find(|(v, _)| admits(g.eco, f, v) == Some(false)).map(|(v, set)| format!("{set} sets {v}"))
                    };
                    if fixes.iter().all(|f| refuses(f).is_some())
                        && let Some(by) = refuses(&fixes[0])
                    {
                        blocked = true;
                        why.push(format!("fix blocked: {by}"));
                    }
                }
                let fresh = d.published.get(..10).and_then(util::parse_date).is_some_and(|days| today - days <= FRESH_DAYS);
                // What calls for action: critical or high at runtime; critical dev-only with no fix the ranges admit;
                // moderate at runtime when its fix is refused by a range, pin or override, when it is new on a
                // direct dependency, or when no release fixes it on a direct dependency (replace or mitigate: the
                // code calls it). A moderate with no fixed version on a transitive package, or new on one, is a nit.
                let proven_runtime_direct = if cargo { direct_runtime[i] } else { direct[i] };
                let shown = if !runtime[i] {
                    if cargo && possible_runtime[i] {
                        high
                            || (blocked && !fixes.is_empty())
                            || (direct_possible_runtime[i] && (fresh || fixes.is_empty()))
                    } else {
                        blocked
                    }
                } else if high {
                    true
                } else {
                    (blocked && !fixes.is_empty()) || (proven_runtime_direct && (fresh || fixes.is_empty()))
                };
                if !shown {
                    continue;
                }
                if fresh {
                    why.push(format!("published {}", &d.published[..10]));
                }
                // The nearest direct dependencies above it.
                let mut via = BTreeSet::new();
                if !direct[i] {
                    let mut seen = vec![false; n];
                    let mut q = VecDeque::from([i]);
                    seen[i] = true;
                    while let Some(c) = q.pop_front() {
                        for &(p, _) in &parents[c] {
                            if seen[p] || g.nodes[p].local.is_some() {
                                continue;
                            }
                            seen[p] = true;
                            if direct[p] {
                                via.insert((!runtime[p], format!("{} {}", g.nodes[p].name, g.nodes[p].version)));
                            } else {
                                q.push_back(p);
                            }
                        }
                    }
                }
                let key = (g.eco.to_string(), nd.name.clone(), nd.version.clone(), id.clone());
                let it = items.entry(key).or_insert_with(|| Item {
                    id: id.clone(),
                    name: nd.name.clone(),
                    version: nd.version.clone(),
                    severity: sev,
                    summary: d.summary.clone(),
                    fix: fixes.first().map(|f| f.to_string()),
                    why: vec![],
                    via: vec![],
                });
                for w in why {
                    if !it.why.contains(&w) {
                        it.why.push(w);
                    }
                }
                for (_, v) in via {
                    if !it.via.contains(&v) {
                        it.via.push(v);
                    }
                }
            }
        }
    }
    let mut out: Vec<Item> = items.into_values().collect();
    out.sort_by(|a, b| b.severity.cmp(&a.severity).then(a.name.cmp(&b.name)).then(a.id.cmp(&b.id)));
    (raw, out)
}

/// The direct dependencies an advisory is listed under (`Item::via`, or the package itself) that the code does not
/// use: an npm runtime dependency of a project (dev tools load by convention, `eslint-plugin-x` as `x`) that no package
/// of any lockfile requires (a peer or a parent keeps it installed: `react-dom` under `next`) and whose name `named`
/// finds nowhere. Removing it removes everything only it pulls in. PyPI is never judged: an import name need not be
/// the distribution's (`yaml` for `pyyaml`).
pub fn removable<G: AsRef<Graph>>(gs: &[G], items: &[Item], named: impl Fn(&[&str]) -> BTreeSet<String>) -> Vec<String> {
    let mut cands: BTreeSet<String> = items.iter().flat_map(|i| if i.via.is_empty() { vec![format!("{} {}", i.name, i.version)] } else { i.via.clone() }).collect();
    for graph in gs {
        let g = graph.as_ref();
        let mut kept: BTreeSet<String> = BTreeSet::new();
        for nd in &g.nodes {
            for e in &nd.edges {
                let to = &g.nodes[e.to];
                let key = format!("{} {}", to.name, to.version);
                if !cands.contains(&key) {
                    continue;
                }
                if g.eco != "npm" || to.local.is_some() || nd.local.is_none() || e.dev {
                    kept.insert(key);
                }
            }
        }
        cands.retain(|c| !kept.contains(c));
    }
    // Only names some graph declares as a runtime direct dependency of a project.
    cands.retain(|c| gs.iter().any(|graph| {
        let g = graph.as_ref();
        g.eco == "npm" && g.nodes.iter().any(|nd| nd.local.is_some() && nd.edges.iter().any(|e| !e.dev && format!("{} {}", g.nodes[e.to].name, g.nodes[e.to].version) == *c))
    }));
    let names: BTreeSet<&str> = cands.iter().filter_map(|c| c.rsplit_once(' ').map(|(n, _)| n)).collect();
    let names: Vec<&str> = names.into_iter().collect();
    let found = if names.is_empty() { BTreeSet::new() } else { named(&names) };
    cands.retain(|c| c.rsplit_once(' ').is_some_and(|(n, _)| !found.contains(n)));
    cands.into_iter().collect()
}

/// Dependency maps of a manifest: declaring a package there is not using it.
const DECLARES: &[&str] = &["dependencies", "devDependencies", "peerDependencies", "optionalDependencies", "peerDependenciesMeta", "bundleDependencies", "bundledDependencies", "overrides", "resolutions", "pnpm"];

/// Which of `names` any file of the repository names, as written anywhere in its text: code and configuration
/// (`usage::Repo`, lockfiles left out), scripts, container and make files, and a `package.json` outside its dependency
/// maps (its scripts and config count). A substring, so a longer name containing it counts too (fail safe).
fn named_in(root: &Path, names: &[&str]) -> BTreeSet<String> {
    let texts = usage_texts(root, &crate::usage::Repo::collect(root));
    names.iter().filter(|n| texts.iter().any(|t| t.contains(**n))).map(|n| n.to_string()).collect()
}

/// The texts `named_in` searches: code and configuration, a `package.json` without its dependency maps, and shell,
/// container and make files.
fn usage_texts(root: &Path, repo: &crate::usage::Repo) -> Vec<String> {
    let mut texts: Vec<String> = vec![];
    for (path, text) in &repo.files {
        if path == "package.json" || path.ends_with("/package.json") {
            match serde_json::from_str::<Value>(text) {
                Ok(Value::Object(mut m)) => {
                    for k in DECLARES {
                        m.remove(*k);
                    }
                    texts.push(Value::Object(m).to_string());
                }
                _ => texts.push(text.clone()),
            }
        } else {
            texts.push(text.clone());
        }
    }
    // Files `Repo` does not read: shell scripts, Dockerfiles, Makefiles, Procfiles.
    for path in &repo.paths {
        let base = path.rsplit('/').next().unwrap_or(path);
        let other = base.starts_with("Dockerfile") || base.ends_with(".dockerfile") || base.ends_with(".sh") || matches!(base, "Makefile" | "makefile" | "GNUmakefile" | "Procfile" | "Justfile" | "justfile");
        if other && let Ok(t) = std::fs::read_to_string(root.join(path)) {
            texts.push(t);
        }
    }
    texts
}

/// Whether `name` appears in `text` as a whole word: not inside a longer name (`fast-glob`, `globalThis`).
fn names_word(text: &str, name: &str) -> bool {
    let word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '$'));
    text.match_indices(name).any(|(i, _)| !word(text[..i].chars().next_back()) && !word(text[i + name.len()..].chars().next()))
}

/// What removing a declared npm direct dependency would do.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Removal {
    /// Packages of the lockfiles (`name version`, not the repository's own projects) that require the same installed
    /// version: it stays locked after the declaration goes.
    pub held_by: Vec<String>,
}

/// For each npm direct dependency `(name, version)` that no file names as a whole word (`usage_texts`; declaring it is
/// not using it), what removing its declaration leaves. PyPI is never judged: an import name need not be the
/// distribution's (`yaml` for `pyyaml`). Used packages are left out.
pub fn unused_direct(root: &Path, repo: &crate::usage::Repo, st: &Stack, deps: &[(String, String)]) -> BTreeMap<String, Removal> {
    let mut out = BTreeMap::new();
    if deps.is_empty() {
        return out;
    }
    let texts = usage_texts(root, repo);
    let gs = graphs(root, st);
    for (name, version) in deps {
        if texts.iter().any(|t| names_word(t, name)) {
            continue;
        }
        let mut held: BTreeSet<String> = BTreeSet::new();
        for g in gs.iter().filter(|g| g.eco == "npm") {
            for nd in g.nodes.iter().filter(|nd| nd.local.is_none()) {
                if nd.edges.iter().any(|e| g.nodes[e.to].name == *name && g.nodes[e.to].version == *version) {
                    held.insert(format!("{} {}", nd.name, nd.version));
                }
            }
        }
        out.insert(name.clone(), Removal { held_by: held.into_iter().collect() });
    }
    out
}

// ----------------------------------------------------------------------------------------------------------- cache

#[derive(Default, Serialize, Deserialize)]
struct Batch {
    /// Per `ecosystem\tname\tversion`: when it was asked, and the (id, modified) pairs OSV returned.
    #[serde(default)]
    results: BTreeMap<String, (u64, Vec<(String, String)>)>,
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn dir(cache: &Path) -> PathBuf {
    cache.join("registry/osv")
}

fn report_path(cache: &Path, root: &Path) -> PathBuf {
    let r = root.canonicalize().unwrap_or(root.to_path_buf());
    dir(cache).join(format!("report-{}.json", &util::sha256_hex(r.to_string_lossy().as_bytes())[..32]))
}

fn doc_path(cache: &Path, id: &str) -> PathBuf {
    dir(cache).join("vulns").join(format!("{}.json", id.replace(['/', '\\'], "_")))
}

fn read_json<T: for<'de> Deserialize<'de>>(p: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(p).ok()?).ok()
}

/// Checks the lockfiles against OSV and keeps the report for the outputs. Returns the requests made.
pub fn refresh(cache: &Path, root: &Path, st: &Stack, stop: &(dyn Fn() -> bool + Sync)) -> usize {
    if crate::privacy::registry_off() {
        return 0;
    }
    let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).timeout_global(Some(Duration::from_secs(20))).build().into();
    let read = |r: Result<ureq::http::Response<ureq::Body>, ureq::Error>| -> Option<Value> {
        let mut r = r.ok().filter(|r| r.status().is_success())?;
        serde_json::from_slice(&r.body_mut().with_config().limit(64 * 1024 * 1024).read_to_vec().ok()?).ok()
    };
    let post = |body: &Value| if stop() { None } else { read(agent.post(format!("{OSV}/querybatch")).header("Content-Type", "application/json").send(serde_json::to_vec(body).unwrap_or_default().as_slice())) };
    let get = |id: &str| if stop() { None } else { read(agent.get(format!("{OSV}/vulns/{id}")).call()) };
    let npm: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).timeout_global(Some(Duration::from_secs(8))).build().into();
    let repos = |eco: &str, name: &str, version: &str| {
        let purl = if eco == "PyPI" { format!("pkg:pypi/{}", crate::pypi::normalize(name)) } else { util::npm_purl(name) };
        crate::deprecations::cached_repository(cache, &purl, version)
    };
    refresh_with(cache, root, st, now(), post, get, |purl| crate::privacy::npm_identity(&npm, purl), repos)
}

/// `refresh` with the clock and the readers given (tests): `identity` is the public npm registry's anonymous answer
/// for a scoped package that needs one (`privacy::Registries::needs_identity`).
pub fn refresh_with(
    cache: &Path,
    root: &Path,
    st: &Stack,
    at: u64,
    post: impl Fn(&Value) -> Option<Value>,
    get: impl Fn(&str) -> Option<Value> + Sync,
    identity: impl Fn(&str) -> Option<bool> + Sync,
    repos: impl Fn(&str, &str, &str) -> Option<String>,
) -> usize {
    let gs = graphs(root, st);
    let mut wanted: BTreeSet<(String, String, String)> = gs.iter().flat_map(|g| g.packages().into_iter().map(|(n, v)| (g.eco.to_string(), n, v))).collect();
    // A scoped package from the public registry while credentials for it are configured may be a paid private one:
    // sent only once npm confirms it public (`privacy`).
    let unconfirmed: Vec<String> =
        wanted.iter().filter(|(e, _, _)| e == "npm").map(|(_, n, _)| util::npm_purl(n)).filter(|p| st.registries.needs_identity(p)).collect::<BTreeSet<_>>().into_iter().collect();
    if !unconfirmed.is_empty() {
        let public = crate::privacy::confirm_public(cache, at, &unconfirmed, identity);
        wanted.retain(|(e, n, _)| e != "npm" || !st.registries.needs_identity(&util::npm_purl(n)) || public.contains(&util::npm_purl(n)));
    }
    if wanted.is_empty() {
        let _ = std::fs::remove_file(report_path(cache, root));
        return 0;
    }
    // A direct dependency is also asked by its source repository (`deprecations::cached_repository`), the version as
    // the repository's tag (OSV's `GIT` ecosystem): a CVE record OSV converts from the CVE list names the repository
    // and no package, so an advisory GitHub has not reviewed reaches no package query (isomorphic-git, multiparty and
    // undici on Insomnia). Only a record with no package entry is taken from that answer, and only when the repository
    // is the package's own (named alike) or the record's summary names the package (a monorepo's tags are every
    // package's).
    let mut by_repo: BTreeSet<((String, String, String), String)> = BTreeSet::new();
    for g in &gs {
        if g.eco == "crates.io" {
            continue;
        }
        for (n, v) in g.direct() {
            let w = (g.eco.to_string(), n.clone(), v.clone());
            if wanted.contains(&w)
                && let Some(r) = repos(g.eco, &n, &v)
            {
                by_repo.insert((w, r));
            }
        }
    }
    for ((_, _, v), r) in &by_repo {
        wanted.insert(("GIT".to_string(), r.clone(), v.clone()));
    }
    let bp = dir(cache).join("batch.json");
    let mut batch: Batch = read_json(&bp).unwrap_or_default();
    let key = |(e, n, v): &(String, String, String)| format!("{e}\t{n}\t{v}");
    let due: Vec<&(String, String, String)> = wanted.iter().filter(|w| batch.results.get(&key(w)).is_none_or(|(t, _)| at.saturating_sub(*t) >= FRESH_SECS)).collect();
    let mut asked = 0;
    for chunk in due.chunks(BATCH) {
        let queries: Vec<Value> = chunk.iter().map(|(e, n, v)| serde_json::json!({"package": {"name": n, "ecosystem": e}, "version": v})).collect();
        asked += 1;
        let Some(res) = post(&serde_json::json!({ "queries": queries })) else { continue };
        let Some(results) = res.get("results").and_then(Value::as_array).filter(|r| r.len() == chunk.len()) else { continue };
        for (w, r) in chunk.iter().zip(results) {
            let vulns = r.get("vulns").and_then(Value::as_array).into_iter().flatten().filter_map(|v| Some((v.get("id")?.as_str()?.to_string(), v.get("modified").and_then(Value::as_str).unwrap_or("").to_string()))).collect();
            batch.results.insert(key(w), (at, vulns));
        }
    }
    // Answers not asked for in 30 days go (lockfiles moved on).
    batch.results.retain(|_, (t, _)| at.saturating_sub(*t) < 30 * 86400);
    if let Ok(b) = serde_json::to_vec(&batch) {
        let _ = util::write_atomic(&bp, &b);
    }
    // Advisory records not cached at the revision the batch named.
    let mut need: BTreeMap<String, String> = BTreeMap::new();
    for w in &wanted {
        for (id, m) in batch.results.get(&key(w)).map(|r| &r.1).into_iter().flatten() {
            need.insert(id.clone(), m.clone());
        }
    }
    let mut docs: BTreeMap<String, Doc> = BTreeMap::new();
    let mut fetch = vec![];
    for (id, m) in &need {
        match read_json::<Doc>(&doc_path(cache, id)) {
            // The batch states `modified` to the microsecond, the record to the nanosecond.
            Some(d) if d.schema == DOC_SCHEMA && d.modified.trim_end_matches('Z').starts_with(m.trim_end_matches('Z')) => {
                // Read, not rewritten: marked as used so the cache's clean-up keeps it (cache_gc.rs).
                crate::cache_gc::used(&doc_path(cache, id));
                docs.insert(id.clone(), d);
            }
            _ => fetch.push(id.clone()),
        }
    }
    util::concurrent(&fetch, util::REQUESTS_AT_ONCE, |id| get(id).map(|v| read_osv(&v)), |i, d| {
        asked += 1;
        if let Some(d) = d {
            if let Ok(b) = serde_json::to_vec(&d) {
                let _ = util::write_atomic(&doc_path(cache, &fetch[i]), &b);
            }
            docs.insert(fetch[i].clone(), d);
        }
        true
    });
    let mut matches: BTreeMap<(String, String, String), Vec<String>> =
        wanted.iter().filter_map(|w| Some((w.clone(), batch.results.get(&key(w))?.1.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>()))).filter(|(_, v)| !v.is_empty()).collect();
    let simple = |s: &str| s.to_ascii_lowercase().replace(['_', '.'], "-");
    for ((eco, n, v), r) in &by_repo {
        let Some(ids) = matches.get(&("GIT".to_string(), r.clone(), v.clone())).cloned() else { continue };
        let own_repo = r.rsplit('/').next().is_some_and(|seg| simple(seg) == simple(n.rsplit('/').next().unwrap_or(n)));
        // The record's range for this repository says which releases it affects (its extracted release spans): a
        // version outside them, or a range naming no release at all, is not taken as affected.
        let inside = |d: &Doc| {
            let Some(installed) = parse_ver(eco, v) else { return false };
            let spans: Vec<&Spans> = d.git_only.iter().filter(|(e, k, _)| e.is_empty() && *k == repo_key(r)).map(|(_, _, s)| s).collect();
            spans.iter().any(|s| in_git_spans(eco, &installed, s))
        };
        let took: Vec<String> = ids
            .into_iter()
            .filter(|id| docs.get(id).is_some_and(|d| !d.fixed.is_empty() && d.fixed.iter().all(|(e, _, _)| e.is_empty()) && (own_repo || simple(&d.summary).contains(&simple(n))) && inside(d)))
            .collect();
        if !took.is_empty() {
            let e = matches.entry((eco.clone(), n.clone(), v.clone())).or_default();
            for id in took {
                if !e.contains(&id) {
                    e.push(id);
                }
            }
        }
    }
    let locks: BTreeMap<String, Vec<crate::stack::Lock>> = gs
        .iter()
        .filter(|g| g.eco == "npm")
        .map(|g| (g.file.clone(), crate::stack::Lock::read_all(&root.join(g.file.rsplit_once('/').map(|(d, _)| d).unwrap_or(".")))))
        .collect();
    let overrides = |g: &Graph, name: &str, installed: &Version| -> Vec<(String, &'static str)> {
        let base = g.file.rsplit('/').next().unwrap_or("");
        locks.get(&g.file).into_iter().flatten().filter(|l| l.file == base).flat_map(|l| l.override_values(name, installed)).collect()
    };
    let today = (at / 86400) as i64;
    let (raw, items) = evaluate(&gs, &matches, &docs, |g, n, v| overrides(g, n, v), today);
    // `removable` is npm-specific; Cargo and PyPI findings must not alter npm's unused-dependency annotations.
    let npm_refs: Vec<&Graph> = gs.iter().filter(|g| g.eco == "npm").collect();
    let (_, npm_items) = evaluate_refs(&npm_refs, &matches, &docs, &overrides, today);
    let unused = removable(&npm_refs, &npm_items, |names| named_in(root, names));
    let rep = Report { checked: at, queried: wanted.iter().filter(|w| w.0 != "GIT").count(), raw, items, unused };
    if let Ok(b) = serde_json::to_vec(&rep) {
        let _ = util::write_atomic(&report_path(cache, root), &b);
    }
    asked
}

/// The last check's report, from the cache alone.
pub fn report(cache: &Path, root: &Path) -> Option<Report> {
    read_json(&report_path(cache, root))
}

/// The shown groups at most: the rest are counted on one line that names `unstale advisories`.
pub const SHOWN_GROUPS: usize = 10;

/// The items under one heading per direct dependency (or set of them) that pulls packages in.
fn groups(r: &Report) -> BTreeMap<String, Vec<&Item>> {
    let mut groups: BTreeMap<String, Vec<&Item>> = BTreeMap::new();
    for it in &r.items {
        let head = if it.via.is_empty() {
            format!("{} {} (direct)", it.name, it.version)
        } else {
            // Runtime dependencies first (`evaluate`).
            let mut via = it.via.clone();
            let more = via.len().saturating_sub(3);
            via.truncate(3);
            format!("via {}{}", via.join(", "), if more > 0 { format!(" and {more} more") } else { String::new() })
        };
        groups.entry(head).or_default().push(it);
    }
    groups
}

/// When every item of a group is listed under unused direct dependencies only (`Report::unused`): the phrase that
/// replaces the conditions (an unused package is not at runtime, and its blocked fix is no route), e.g.
/// "unused: removing nuxt-og-image clears 6 advisories".
fn clears(r: &Report, its: &[&Item]) -> Option<String> {
    let mut deps: Vec<String> = vec![];
    for it in its {
        let own = if it.via.is_empty() { vec![format!("{} {}", it.name, it.version)] } else { it.via.clone() };
        for d in own {
            if !r.unused.contains(&d) {
                return None;
            }
            let name = d.rsplit_once(' ').map_or(d.clone(), |(n, _)| n.to_string());
            if !deps.contains(&name) {
                deps.push(name);
            }
        }
    }
    let n = its.len();
    Some(format!("unused: removing {} clears {n} advisor{}", deps.join(" and "), if n == 1 { "y" } else { "ies" }))
}

/// `clears` for a group, counting every item listed under the same unused dependencies only: removal clears the
/// advisories of all their groups (deer-flow: 6 via nuxt-og-image and 3 on it, 9).
fn clear_phrase(r: &Report, its: &[&Item]) -> Option<String> {
    clears(r, its)?;
    let mine = |i: &Item| if i.via.is_empty() { vec![format!("{} {}", i.name, i.version)] } else { i.via.clone() };
    let deps: BTreeSet<String> = its.iter().flat_map(|i| mine(i)).collect();
    let with: Vec<&Item> = r.items.iter().filter(|i| mine(i).iter().any(|d| deps.contains(d)) && mine(i).iter().all(|d| r.unused.contains(d))).collect();
    clears(r, &with)
}

/// An item's conditions, or the removal phrase in place of the runtime and fix conditions (its date stays).
fn why(it: &Item, clear: Option<&String>) -> String {
    match clear {
        None => it.why.join("; "),
        Some(c) => std::iter::once(c.clone()).chain(it.why.iter().filter(|w| w.starts_with("published ")).cloned()).collect::<Vec<_>>().join("; "),
    }
}

fn clean(t: &str) -> String {
    t.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

/// The report in short: one line per direct dependency (or set of them), with the count by severity and the worst
/// advisory; the worst groups first, at most `SHOWN_GROUPS`. Summaries are OSV's text, shown as data.
pub fn lines(r: &Report) -> Vec<String> {
    let mut gs: Vec<(String, Vec<&Item>)> = groups(r).into_iter().collect();
    // Items are sorted worst first (`evaluate`), so each group's first item is its worst.
    gs.sort_by(|(ha, a), (hb, b)| b[0].severity.cmp(&a[0].severity).then(b.len().cmp(&a.len())).then(ha.cmp(hb)));
    let mut out = vec![];
    for (head, its) in gs.iter().take(SHOWN_GROUPS) {
        let w = its[0];
        // The version that fixes every advisory on the worst package version, when each has one.
        let same: Vec<&&Item> = its.iter().filter(|i| i.name == w.name && i.version == w.version).collect();
        // The worst advisory's own fix beside its id, and, when it differs, the one that fixes them all: one fix
        // version per advisory.
        let all = same.iter().all(|i| i.fix.is_some()).then(|| same.iter().filter_map(|i| i.fix.as_deref()).max_by_key(|f| util::parse_version(f).or_else(|| crate::pypi::parse_version(f)))).flatten();
        let fix = match (w.fix.as_deref(), all) {
            (Some(own), Some(all)) if own != all => format!(" → {own} ({all} fixes all {})", same.len()),
            (Some(own), _) => format!(" → {own}"),
            _ => String::new(),
        };
        let clear = clear_phrase(r, its);
        let worst = format!("{} {} {}{fix} · {} · {} (https://osv.dev/vulnerability/{})", w.severity.word(), w.name, w.version, why(w, clear.as_ref()), clean(&w.summary), w.id);
        if its.len() == 1 {
            out.push(format!("{head}: {worst}"));
            continue;
        }
        let mut counts: BTreeMap<Severity, usize> = BTreeMap::new();
        let mut others: Vec<String> = vec![];
        for it in its {
            *counts.entry(it.severity).or_default() += 1;
            let p = format!("{} {}", it.name, it.version);
            if p != format!("{} {}", w.name, w.version) && !others.contains(&p) {
                others.push(p);
            }
        }
        let counts: Vec<String> = counts.iter().rev().map(|(s, n)| format!("{n} {}", s.word())).collect();
        let also = if others.is_empty() { String::new() } else { format!(" · also {}", others.join(", ")) };
        out.push(format!("{head}: {} advisories ({}), worst {worst}{also}", its.len(), counts.join(", ")));
    }
    if gs.len() > SHOWN_GROUPS {
        let rest = &gs[SHOWN_GROUPS..];
        let n: usize = rest.iter().map(|(_, its)| its.len()).sum();
        out.push(format!("and {} more dependenc{} with {n} advisor{} (`unstale advisories` lists every one)", rest.len(), if rest.len() == 1 { "y" } else { "ies" }, if n == 1 { "y" } else { "ies" }));
    }
    out
}

/// The report in full (`unstale advisories`): one heading per direct dependency (or set of them), the advisories
/// under it. Summaries are OSV's text, shown as data.
pub fn detail_lines(r: &Report) -> Vec<String> {
    let mut out = vec![];
    for (head, its) in groups(r) {
        let clear = clear_phrase(r, &its);
        out.push(format!("{head}:"));
        // Several advisories on one package version read as one line: the version that fixes them all, the count by
        // severity, the worst one's summary, then the ids.
        let mut by_pkg: BTreeMap<(&str, &str), Vec<&Item>> = BTreeMap::new();
        for it in &its {
            by_pkg.entry((it.name.as_str(), it.version.as_str())).or_default().push(it);
        }
        for ((name, version), its) in by_pkg {
            if its.len() < 3 {
                for it in its {
                    let fix = it.fix.as_ref().map(|f| format!(" → {f}")).unwrap_or_default();
                    out.push(format!("  {} {} · {name} {version}{fix} · {} · {} (https://osv.dev/vulnerability/{})", it.id, it.severity.word(), why(it, clear.as_ref()), clean(&it.summary), it.id));
                }
                continue;
            }
            let fix = if its.iter().all(|i| i.fix.is_some()) {
                its.iter().filter_map(|i| i.fix.as_deref()).max_by_key(|f| util::parse_version(f).or_else(|| crate::pypi::parse_version(f))).map(|f| format!(" → {f}")).unwrap_or_default()
            } else {
                String::new()
            };
            let mut counts: BTreeMap<Severity, usize> = BTreeMap::new();
            let mut why: Vec<&str> = vec![];
            if let Some(c) = &clear {
                why.push(c);
            }
            for it in &its {
                *counts.entry(it.severity).or_default() += 1;
                for w in it.why.iter().filter(|w| clear.is_none() || w.starts_with("published ")) {
                    // "published 2026-09-30" once per date, the rest once.
                    if !why.contains(&w.as_str()) {
                        why.push(w);
                    }
                }
            }
            let counts: Vec<String> = counts.iter().rev().map(|(s, n)| format!("{n} {}", s.word())).collect();
            let ids: Vec<&str> = its.iter().map(|i| i.id.as_str()).collect();
            out.push(format!("  {} advisories ({}) · {name} {version}{fix} · {} · worst: {}", its.len(), counts.join(", "), why.join("; "), clean(&its[0].summary)));
            out.push(format!("    {}", ids.join(", ")));
        }
    }
    out
}

/// One summary line: shown against matched.
pub fn summary(r: &Report) -> String {
    format!(
        "{} of {} advisor{} on {} locked package versions call for action (critical or high at runtime or on a potentially active Cargo dependency, moderate at runtime with a blocked fix, or on a direct dependency when new or when no release fixes it, or critical outside proven runtime with no fix the ranges admit); the rest are counted, not shown",
        r.items.len(),
        r.raw,
        if r.raw == 1 { "y" } else { "ies" },
        r.queried
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn write(root: &Path, path: &str, text: &str) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn cargo_stack(root: &Path) -> Stack {
        crate::stack::detect_in(root, &crate::privacy::Env::default()).unwrap()
    }

    const CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";

    #[test]
    fn a_cargo_fixture_project_is_never_queried_and_its_configuration_does_not_reach_the_application() {
        let root = tempfile::tempdir().unwrap();
        let lock = |name: &str, dep: &str| format!("version = 3\n\n[[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\ndependencies = [\"{dep}\"]\n\n[[package]]\nname = \"{dep}\"\nversion = \"1.0.0\"\nsource = \"{CRATES_IO}\"\n");
        write(root.path(), "Cargo.toml", "[package]\nname = \"app\"\nversion = \"0.1.0\"\n[dependencies]\nserde = \"1\"\n");
        write(root.path(), "Cargo.lock", &lock("app", "serde"));
        write(root.path(), "tests/fixtures/proj/Cargo.toml", "[package]\nname = \"proj\"\nversion = \"0.1.0\"\n[dependencies]\ninternal-only = \"1\"\n");
        write(root.path(), "tests/fixtures/proj/Cargo.lock", &lock("proj", "internal-only"));
        write(root.path(), "tests/fixtures/proj/.cargo/config.toml", "[source.crates-io]\nreplace-with = \"corp\"\n[source.corp]\nregistry = \"https://corp.invalid/index\"\n");
        let st = cargo_stack(root.path());
        let gs = graphs(root.path(), &st);
        let node = |name: &str| gs.iter().flat_map(|g| &g.nodes).find(|n| n.name == name);
        assert!(node("internal-only").is_none(), "Cargo discovery leaves test, example and fixture projects out: nothing of theirs reaches OSV");
        assert!(!node("serde").unwrap().private, "the fixture's configuration does not reach the application");
    }

    /// Cargo writes a dependency as its bare name whenever one package of the lockfile has that name, as most do.
    #[test]
    fn cargo_graph_reads_the_bare_references_cargo_writes_for_unambiguous_dependencies() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            "Cargo.toml",
            "[workspace]\nmembers = [\"util\"]\n[package]\nname = \"app\"\nversion = \"1.0.0\"\n[dependencies]\nregex = \"1.5\"\nutil = { path = \"util\" }\n",
        );
        write(root.path(), "util/Cargo.toml", "[package]\nname = \"util\"\nversion = \"0.1.0\"\n[dependencies]\nleaf-crate = \"2\"\n");
        write(
            root.path(),
            "Cargo.lock",
            &format!(
                "version = 3\n\n[[package]]\nname = \"app\"\nversion = \"1.0.0\"\ndependencies = [\n \"regex\",\n \"util\",\n]\n\n[[package]]\nname = \"regex\"\nversion = \"1.5.4\"\nsource = \"{CRATES_IO}\"\ndependencies = [\"memchr 2.4.1\"]\n\n[[package]]\nname = \"memchr\"\nversion = \"2.4.1\"\nsource = \"{CRATES_IO}\"\n\n[[package]]\nname = \"util\"\nversion = \"0.1.0\"\ndependencies = [\"leaf-crate\"]\n\n[[package]]\nname = \"leaf-crate\"\nversion = \"2.0.0\"\nsource = \"{CRATES_IO}\"\n"
            ),
        );
        let st = cargo_stack(root.path());
        let gs = graphs(root.path(), &st);
        assert_eq!(gs.len(), 1);
        let g = &gs[0];
        assert_eq!(
            g.direct(),
            BTreeSet::from([("leaf-crate".into(), "2.0.0".into()), ("regex".into(), "1.5.4".into())]),
            "bare references from both workspace members establish their declarations"
        );
        let regex = g.nodes.iter().position(|n| n.name == "regex").unwrap();
        let memchr = g.nodes.iter().position(|n| n.name == "memchr").unwrap();
        assert!(g.nodes[regex].edges.iter().any(|e| e.to == memchr), "a `name version` reference is a lock edge");

        let matches = BTreeMap::from([
            (("crates.io".into(), "regex".into(), "1.5.4".into()), vec!["GHSA-regex".into()]),
            (("crates.io".into(), "memchr".into(), "2.4.1".into()), vec!["GHSA-memchr".into()]),
        ]);
        let docs = BTreeMap::from([
            ("GHSA-regex".into(), doc(Some(Severity::High), "2025-01-01T00:00:00Z", &[("crates.io", "regex", &["1.5.5"])], &[])),
            ("GHSA-memchr".into(), doc(Some(Severity::High), "2025-01-01T00:00:00Z", &[("crates.io", "memchr", &["2.4.2"])], &[])),
        ]);
        let (raw, items) = evaluate(&gs, &matches, &docs, |_, _, _| vec![], util::parse_date("2026-10-18").unwrap());
        assert_eq!(raw, 2);
        let regex_item = items.iter().find(|i| i.name == "regex").expect("a high advisory on a direct runtime crate calls for action");
        assert_eq!(regex_item.why, vec!["high at runtime"]);
        let memchr_item = items.iter().find(|i| i.name == "memchr").expect("a transitive crate is grouped under its direct dependency");
        assert_eq!(memchr_item.via, vec!["regex 1.5.4"]);
    }

    #[test]
    fn cargo_graph_uses_source_identity_aliases_and_unknown_transitive_evidence() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            "Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"1.0.0\"\n[dependencies]\nlocal-serde = { package = \"serde\", version = \"^1.0\" }\n",
        );
        write(
            root.path(),
            "Cargo.lock",
            &format!(
                "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"1.0.0\"\ndependencies = [\"serde 1.0.0 ({CRATES_IO})\"]\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\nsource = \"{CRATES_IO}\"\ndependencies = [\"leaf-crate 2.0.0 ({CRATES_IO})\"]\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\nsource = \"registry+https://private.example/index\"\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\nsource = \"git+https://git.example/repo#revision\"\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\nsource = \"path+file:///private/path\"\n\n[[package]]\nname = \"leaf-crate\"\nversion = \"2.0.0\"\nsource = \"{CRATES_IO}\"\n"
            ),
        );
        let st = cargo_stack(root.path());
        let gs = graphs(root.path(), &st);
        assert_eq!(gs.len(), 1);
        let g = &gs[0];
        assert_eq!(g.eco, "crates.io");
        assert_eq!(g.file, "Cargo.lock");
        assert_eq!(
            g.direct(),
            BTreeSet::from([("serde".into(), "1.0.0".into())])
        );
        assert!(g.packages().contains(&("serde".into(), "1.0.0".into())));
        assert!(
            g.packages()
                .contains(&("leaf-crate".into(), "2.0.0".into()))
        );
        assert_eq!(
            g.nodes.iter().filter(|n| n.name == "serde").count(),
            4,
            "crates.io, alternate-registry, git, and path identities remain distinct"
        );
        assert_eq!(
            g.nodes
                .iter()
                .filter(|n| n.name == "serde" && !n.private)
                .count(),
            1
        );
        assert_eq!(
            g.nodes
                .iter()
                .find(|n| n.name == "leaf-crate")
                .unwrap()
                .edges
                .len(),
            0
        );
        let leaf = g.nodes.iter().position(|n| n.name == "leaf-crate").unwrap();
        let serde = g
            .nodes
            .iter()
            .position(|n| n.name == "serde" && !n.private)
            .unwrap();
        let edge = g.nodes[serde].edges.iter().find(|e| e.to == leaf).unwrap();
        assert_eq!(edge.kind, DependencyKind::Unknown);
        assert!(!edge.conditional);
        let direct = g
            .nodes
            .iter()
            .find(|n| n.local.as_deref() == Some("."))
            .unwrap();
        let declared = direct
            .edges
            .iter()
            .find(|e| g.nodes[e.to].name == "serde")
            .unwrap();
        assert_eq!(declared.range.as_deref(), Some("^1.0"));
        assert_eq!(declared.kind, DependencyKind::Runtime);
        assert_eq!(
            g.nodes[serde].name, "serde",
            "the manifest alias is not package identity"
        );

        let mut matches = BTreeMap::from([
            (
                ("crates.io".into(), "serde".into(), "1.0.0".into()),
                vec!["RUSTSEC-serde".into()],
            ),
            (
                ("crates.io".into(), "leaf-crate".into(), "2.0.0".into()),
                vec!["RUSTSEC-leaf".into()],
            ),
        ]);
        let docs = BTreeMap::from([
            (
                "RUSTSEC-serde".into(),
                doc(
                    Some(Severity::High),
                    "2025-01-01T00:00:00Z",
                    &[("crates.io", "serde", &["1.1.0"])],
                    &[],
                ),
            ),
            (
                "RUSTSEC-leaf".into(),
                doc(
                    Some(Severity::High),
                    "2025-01-01T00:00:00Z",
                    &[("crates.io", "leaf-crate", &["2.1.0"])],
                    &[],
                ),
            ),
        ]);
        let (raw, items) = evaluate(
            &gs,
            &matches,
            &docs,
            |_, _, _| vec![],
            util::parse_date("2026-10-18").unwrap(),
        );
        assert_eq!(
            raw, 2,
            "the private same-name/version node cannot inherit a public match"
        );
        let serde_item = items.iter().find(|i| i.name == "serde").unwrap();
        assert_eq!(serde_item.why, vec!["high at runtime"]);
        assert_eq!(serde_item.via, Vec::<String>::new());
        let leaf_item = items.iter().find(|i| i.name == "leaf-crate").unwrap();
        assert_eq!(leaf_item.via, vec!["serde 1.0.0"]);
        assert_eq!(leaf_item.why, vec!["high on a potentially active Cargo dependency"]);
        assert!(!leaf_item.why.iter().any(|w| w == "high at runtime"));

        let mut mixed = gs;
        mixed.push(npm_lock(
            r#"{"packages":{"":{"dependencies":{"serde":"1.0.0"}},"node_modules/serde":{"version":"1.0.0"}}}"#,
            ".",
            "package-lock.json",
        ));
        matches.insert(("npm".into(), "serde".into(), "1.0.0".into()), vec!["RUSTSEC-serde".into()]);
        let (_, mixed_items) = evaluate(&mixed, &matches, &docs, |_, _, _| vec![], util::parse_date("2026-10-18").unwrap());
        assert_eq!(mixed_items.iter().filter(|i| i.name == "serde").count(), 2, "ecosystem identities do not coalesce in evaluation");

        let cache = tempfile::tempdir().unwrap();
        let bodies = Mutex::new(Vec::<Value>::new());
        let post = |body: &Value| {
            bodies.lock().unwrap().push(body.clone());
            Some(
                serde_json::json!({"results": vec![serde_json::json!({}); body["queries"].as_array().unwrap().len()]}),
            )
        };
        refresh_with(
            cache.path(),
            root.path(),
            &st,
            1_800_000_000,
            post,
            |_| None,
            |_| panic!("Cargo must not use npm identity checks"),
            |_, _, _| panic!("Cargo must not use repository OSV queries"),
        );
        let bodies = bodies.into_inner().unwrap();
        assert_eq!(bodies.len(), 1);
        let queries = bodies[0]["queries"].as_array().unwrap();
        assert_eq!(queries.len(), 2);
        assert!(
            queries
                .iter()
                .all(|q| q["package"]["ecosystem"] == "crates.io")
        );
        let requested: BTreeSet<(String, String)> = queries
            .iter()
            .map(|q| {
                (
                    q["package"]["name"].as_str().unwrap().into(),
                    q["version"].as_str().unwrap().into(),
                )
            })
            .collect();
        assert_eq!(
            requested,
            BTreeSet::from([
                ("serde".into(), "1.0.0".into()),
                ("leaf-crate".into(), "2.0.0".into())
            ])
        );
        let body = bodies[0].to_string();
        assert!(
            !body.contains("private.example")
                && !body.contains("crates.io-index")
                && !body.contains("git.example")
                && !body.contains("private/path")
        );
    }

    #[test]
    fn cargo_graphs_follow_explicit_workspace_and_standalone_lock_associations() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            "Cargo.toml",
            "[workspace]\nmembers = [\"members/app\", \"members/lib\"]\nexclude = [\"nested\"]\n",
        );
        write(
            root.path(),
            "members/app/Cargo.toml",
            "[package]\nname=\"app\"\nversion=\"1.0.0\"\n[dependencies]\nserde=\"1\"\n",
        );
        write(
            root.path(),
            "members/lib/Cargo.toml",
            "[package]\nname=\"lib-member\"\nversion=\"1.0.0\"\n[lib]\npath=\"src/lib.rs\"\n[dev-dependencies]\nrand=\"1\"\n",
        );
        write(
            root.path(),
            "nested/Cargo.toml",
            "[package]\nname=\"nested\"\nversion=\"1.0.0\"\n[dependencies]\nnested-only=\"1\"\n",
        );
        write(
            root.path(),
            "Cargo.lock",
            &format!(
                "[[package]]\nname=\"app\"\nversion=\"1.0.0\"\ndependencies=[\"serde 1.0.0 ({CRATES_IO})\"]\n[[package]]\nname=\"lib-member\"\nversion=\"1.0.0\"\ndependencies=[\"rand 1.0.0 ({CRATES_IO})\"]\n[[package]]\nname=\"serde\"\nversion=\"1.0.0\"\nsource=\"{CRATES_IO}\"\n[[package]]\nname=\"rand\"\nversion=\"1.0.0\"\nsource=\"{CRATES_IO}\"\n"
            ),
        );
        write(
            root.path(),
            "nested/Cargo.lock",
            &format!(
                "[[package]]\nname=\"nested\"\nversion=\"1.0.0\"\ndependencies=[\"nested-only 1.0.0 ({CRATES_IO})\"]\n[[package]]\nname=\"nested-only\"\nversion=\"1.0.0\"\nsource=\"{CRATES_IO}\"\n"
            ),
        );
        let st = cargo_stack(root.path());
        let gs = graphs(root.path(), &st);
        assert_eq!(gs.len(), 2);
        let workspace = gs.iter().find(|g| g.file == "Cargo.lock").unwrap();
        let standalone = gs.iter().find(|g| g.file == "nested/Cargo.lock").unwrap();
        assert_eq!(
            workspace.direct(),
            BTreeSet::from([
                ("rand".into(), "1.0.0".into()),
                ("serde".into(), "1.0.0".into())
            ])
        );
        assert!(
            workspace
                .nodes
                .iter()
                .any(|n| n.local.as_deref() == Some("members/app"))
        );
        assert!(
            workspace
                .nodes
                .iter()
                .any(|n| n.local.as_deref() == Some("members/lib"))
        );
        assert!(
            !workspace
                .nodes
                .iter()
                .any(|n| n.local.as_deref() == Some(".")),
            "virtual workspaces have no root package"
        );
        assert_eq!(
            standalone.direct(),
            BTreeSet::from([("nested-only".into(), "1.0.0".into())])
        );
        assert!(
            standalone
                .nodes
                .iter()
                .any(|n| n.local.as_deref() == Some("nested"))
        );
        assert!(
            !standalone
                .packages()
                .iter()
                .any(|(n, _)| n == "serde" || n == "rand")
        );
    }

    #[test]
    fn cargo_privacy_blocks_source_replacement_and_all_private_packages_before_osv() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            "Cargo.toml",
            "[package]\nname=\"app\"\nversion=\"1.0.0\"\n[dependencies]\nserde=\"1\"\n",
        );
        write(
            root.path(),
            "Cargo.lock",
            &format!(
                "[[package]]\nname=\"app\"\nversion=\"1.0.0\"\ndependencies=[\"serde 1.0.0 ({CRATES_IO})\"]\n[[package]]\nname=\"serde\"\nversion=\"1.0.0\"\nsource=\"{CRATES_IO}\"\n"
            ),
        );
        write(
            root.path(),
            ".cargo/config.toml",
            "[source.crates-io]\nreplace-with=\"mirror\"\n[source.mirror]\nregistry=\"https://mirror.example/index\"\n",
        );
        let st = cargo_stack(root.path());
        let cache = tempfile::tempdir().unwrap();
        let calls = Mutex::new(0usize);
        let asked = refresh_with(
            cache.path(),
            root.path(),
            &st,
            1_800_000_000,
            |_| {
                *calls.lock().unwrap() += 1;
                None
            },
            |_| None,
            |_| None,
            |_, _, _| None,
        );
        assert_eq!(asked, 0);
        assert_eq!(
            *calls.lock().unwrap(),
            0,
            "replacement must exclude even crates.io-looking lock sources"
        );
    }

    #[test]
    fn source_less_external_patch_packages_are_never_sent_to_osv() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            "Cargo.toml",
            "[package]\nname=\"app\"\nversion=\"1.0.0\"\n[dependencies]\ncorp-secret=\"1.0\"\n[patch.crates-io]\ncorp-secret={path=\"../private/corp-secret\"}\n",
        );
        write(
            root.path(),
            "Cargo.lock",
            "[[package]]\nname=\"app\"\nversion=\"1.0.0\"\ndependencies=[\"corp-secret 1.0.0\"]\n[[package]]\nname=\"corp-secret\"\nversion=\"1.0.0\"\n",
        );
        let st = cargo_stack(root.path());
        let gs = graphs(root.path(), &st);
        assert!(gs[0].packages().is_empty(), "a path-patched crate is not a public crates.io package");
    }

    #[test]
    fn cargo_dependency_kinds_conditions_and_cargo_semver_are_conservative() {
        let root = tempfile::tempdir().unwrap();
        write(
            root.path(),
            "Cargo.toml",
            "[package]\nname=\"app\"\nversion=\"1.0.0\"\n[dependencies]\nruntime-crate=\"1\"\noptional-crate={version=\"=1.0.0\", optional=true}\n[dev-dependencies]\ndev-crate=\"1\"\n[build-dependencies]\nbuild-crate=\"=1.0.0\"\n[target.'cfg(unix)'.dependencies]\ntarget-crate=\"=1.0.0\"\n",
        );
        let names = [
            "runtime-crate",
            "optional-crate",
            "dev-crate",
            "build-crate",
            "target-crate",
        ];
        let root_edges = names
            .iter()
            .map(|name| format!("{:?}", format!("{name} 1.0.0 ({CRATES_IO})")))
            .collect::<Vec<_>>()
            .join(", ");
        let mut lock =
            format!("[[package]]\nname=\"app\"\nversion=\"1.0.0\"\ndependencies=[{root_edges}]\n");
        for name in names {
            lock.push_str(&format!(
                "\n[[package]]\nname={name:?}\nversion=\"1.0.0\"\nsource={CRATES_IO:?}\n"
            ));
        }
        write(root.path(), "Cargo.lock", &lock);
        let st = cargo_stack(root.path());
        let gs = graphs(root.path(), &st);
        let g = &gs[0];
        let root_node = g
            .nodes
            .iter()
            .find(|n| n.local.as_deref() == Some("."))
            .unwrap();
        let edge = |name: &str| {
            root_node
                .edges
                .iter()
                .find(|e| g.nodes[e.to].name == name)
                .unwrap()
        };
        assert_eq!(edge("runtime-crate").kind, DependencyKind::Runtime);
        assert_eq!(edge("dev-crate").kind, DependencyKind::Development);
        assert_eq!(edge("build-crate").kind, DependencyKind::Build);
        assert!(edge("optional-crate").conditional);
        assert!(edge("target-crate").conditional);
        assert_eq!(edge("target-crate").target.as_deref(), Some("cfg(unix)"));
        assert_eq!(
            g.direct().len(),
            names.len(),
            "directness is independent of dependency kind/condition"
        );

        let docs: BTreeMap<String, Doc> = BTreeMap::from([
            (
                "RUSTSEC-build".into(),
                doc(
                    Some(Severity::Critical),
                    "2025-01-01T00:00:00Z",
                    &[("crates.io", "build-crate", &["1.1.0"])],
                    &[],
                ),
            ),
            (
                "RUSTSEC-optional".into(),
                doc(
                    Some(Severity::High),
                    "2025-01-01T00:00:00Z",
                    &[("crates.io", "optional-crate", &["1.1.0"])],
                    &[],
                ),
            ),
            (
                "RUSTSEC-runtime".into(),
                doc(
                    Some(Severity::High),
                    "2025-01-01T00:00:00Z",
                    &[("crates.io", "runtime-crate", &["1.1.0"])],
                    &[],
                ),
            ),
            (
                "RUSTSEC-target".into(),
                doc(
                    Some(Severity::High),
                    "2025-01-01T00:00:00Z",
                    &[("crates.io", "target-crate", &["1.1.0"])],
                    &[],
                ),
            ),
        ]);
        let matches: BTreeMap<(String, String, String), Vec<String>> = docs
            .keys()
            .map(|id| {
                let name = id.strip_prefix("RUSTSEC-").unwrap().to_string() + "-crate";
                (("crates.io".into(), name, "1.0.0".into()), vec![id.clone()])
            })
            .collect();
        let (_, items) = evaluate(
            &gs,
            &matches,
            &docs,
            |_, _, _| vec![],
            util::parse_date("2026-10-18").unwrap(),
        );
        assert!(
            items
                .iter()
                .any(|i| i.name == "runtime-crate" && i.why == ["high at runtime"])
        );
        let build = items.iter().find(|i| i.name == "build-crate").unwrap();
        assert!(build.why.iter().any(|w| w.starts_with("fix blocked:")));
        assert!(!build.why.iter().any(|w| w.contains("at runtime")));
        let conditional = items.iter().find(|i| i.name == "optional-crate").unwrap();
        assert_eq!(conditional.why[0], "high on a potentially active Cargo dependency");
        assert!(conditional.why[1..].iter().any(|w| w.starts_with("fix blocked:")), "Cargo.lock resolves every feature and target, so its `=1.0.0` blocks the fix: {:?}", conditional.why);
        let conditional = items.iter().find(|i| i.name == "target-crate").unwrap();
        assert_eq!(conditional.why[0], "high on a potentially active Cargo dependency");
        assert!(conditional.why[1..].iter().any(|w| w.starts_with("fix blocked:")), "Cargo.lock resolves every feature and target, so its `=1.0.0` blocks the fix: {:?}", conditional.why);
        assert!(!items.iter().any(|i| i.name == "dev-crate"));

        let version = Version::parse("1.2.3-alpha.1").unwrap();
        assert_eq!(
            cargo_satisfies(&Version::parse("1.2.3").unwrap(), "^1.2"),
            Some(true)
        );
        assert_eq!(
            cargo_satisfies(&Version::parse("1.2.9").unwrap(), "~1.2"),
            Some(true)
        );
        assert_eq!(
            cargo_satisfies(&Version::parse("2.0.0").unwrap(), "*"),
            Some(true)
        );
        assert_eq!(
            cargo_satisfies(&Version::parse("1.9.0").unwrap(), ">=1.2.3, <2"),
            Some(true)
        );
        assert_eq!(cargo_satisfies(&version, "^1.2.3"), Some(false));
        assert_eq!(
            util::npm_satisfies(&version, "^1.2.3"),
            Some(true),
            "npm's prerelease handling must not be reused for Cargo"
        );
        assert_eq!(cargo_satisfies(&version, "=1.2.3-alpha.1"), Some(true));
        assert_eq!(
            cargo_satisfies(&Version::parse("1.2.3").unwrap(), "not a range"),
            None
        );
        assert_eq!(
            cargo_satisfies(&Version::parse("1.2.3").unwrap(), ">=1.2 <2"),
            None
        );
        assert!(parse_ver("crates.io", "v1.2.3").is_none());
        assert!(parse_ver("crates.io", "1.2").is_none());
        assert!(parse_ver("crates.io", "1.2.3").is_some());
    }


    #[test]
    fn a_package_is_named_as_a_whole_word_only() {
        // happy-dom: glob is declared, and only `globalThis` and `fast-glob` say "glob".
        assert!(!names_word("globalThis.x; import fg from 'fast-glob'; const glob_x = 1;", "glob"));
        assert!(names_word("import { sync } from 'glob';", "glob"));
        assert!(names_word("\"clean\": \"glob src/**\"", "glob"));
    }

    fn doc(sev: Option<Severity>, published: &str, fixed: &[(&str, &str, &[&str])], aliases: &[&str]) -> Doc {
        Doc {
            modified: "m".into(),
            published: published.into(),
            summary: "s".into(),
            severity: sev,
            aliases: aliases.iter().map(|a| a.to_string()).collect(),
            fixed: fixed.iter().map(|(e, n, f)| (e.to_string(), n.to_string(), f.iter().map(|x| x.to_string()).collect())).collect(),
            withdrawn: false,
            stated_fixed: vec![],
            git_only: vec![],
            schema: DOC_SCHEMA,
        }
    }

    const NPM_LOCK: &str = r#"{"lockfileVersion": 3, "packages": {
        "": {"name": "app", "dependencies": {"@react-router/serve": "7.18.2", "markdown-it": "^14.1.0", "pinned": "1.0.0"}, "devDependencies": {"jest": "^29"}},
        "node_modules/@react-router/serve": {"version": "7.18.2", "dependencies": {"express": "^4.21.0"}},
        "node_modules/express": {"version": "4.21.2", "dependencies": {"proxy-addr": "~2.0.7"}},
        "node_modules/proxy-addr": {"version": "2.0.7"},
        "node_modules/markdown-it": {"version": "14.1.0"},
        "node_modules/pinned": {"version": "1.0.0"},
        "node_modules/@acme/secret": {"version": "1.0.0", "resolved": "https://npm.acme.internal/@acme/secret/-/secret-1.0.0.tgz"},
        "node_modules/@corp/tool": {"version": "2.0.0", "resolved": "https://registry.npmjs.org/@corp/tool/-/tool-2.0.0.tgz"},
        "node_modules/jest": {"version": "29.0.0", "dev": true, "dependencies": {"braces": "^3.0.2"}},
        "node_modules/braces": {"version": "3.0.2", "dev": true},
        "node_modules/jest/node_modules/braces": {"version": "2.0.0", "dev": true}
    }}"#;

    fn run(g: Graph, docs: &[(&str, Doc)], m: &[(&str, &str, &[&str])], today: &str) -> (usize, Vec<Item>) {
        let matches = m.iter().map(|(n, v, ids)| ((g.eco.to_string(), n.to_string(), v.to_string()), ids.iter().map(|i| i.to_string()).collect())).collect();
        let docs = docs.iter().map(|(i, d)| (i.to_string(), d.clone())).collect();
        evaluate(&[g], &matches, &docs, |_, _, _| vec![], util::parse_date(today).unwrap())
    }

    #[test]
    fn npm_lock_resolves_like_node_and_marks_the_conditions() {
        let g = npm_lock(NPM_LOCK, ".", "package-lock.json");
        assert!(g.packages().contains(&("braces".into(), "2.0.0".into())), "a nested copy is its own package version");
        assert!(!g.packages().iter().any(|(n, _)| n == "@acme/secret"), "a private registry's package is never sent");
        let docs = [
            // (a) high, runtime, through an unused direct dependency: grouped under it.
            ("GHSA-proxy", doc(Some(Severity::High), "2025-01-01T00:00:00Z", &[("npm", "proxy-addr", &["2.0.8"])], &[])),
            // A moderate runtime advisory with a fix the ranges admit, old: a nit, dropped.
            ("GHSA-md", doc(Some(Severity::Moderate), "2025-01-01T00:00:00Z", &[("npm", "markdown-it", &["14.1.1"])], &[])),
            // (b) the manifest's exact pin refuses the fix.
            ("GHSA-pin", doc(Some(Severity::Moderate), "2025-01-01T00:00:00Z", &[("npm", "pinned", &["1.0.1"])], &[])),
            // Dev-only and moderate: dropped even with no fix and fresh.
            ("GHSA-braces", doc(Some(Severity::Moderate), "2026-10-01T00:00:00Z", &[], &[])),
            // Dev-only and high, no fix, fresh: dropped (a development tool's DoS is not worth acting on).
            ("GHSA-braces2", doc(Some(Severity::High), "2026-10-01T00:00:00Z", &[], &[])),
            // Dev-only and critical, no fix: shown (c).
            ("MAL-braces", doc(None, "2024-01-01T00:00:00Z", &[], &[])),
            // Dev-only and critical with a fix the ranges admit: dropped.
            ("GHSA-braces3", doc(Some(Severity::Critical), "2024-01-01T00:00:00Z", &[("npm", "braces", &["3.0.3"])], &[])),
        ];
        let mut docs = docs.to_vec();
        docs[5].1.severity = Some(Severity::Critical); // `read_osv` rates MAL- records critical
        let (raw, items) = run(
            g,
            &docs,
            &[("proxy-addr", "2.0.7", &["GHSA-proxy"]), ("markdown-it", "14.1.0", &["GHSA-md"]), ("pinned", "1.0.0", &["GHSA-pin"]), ("braces", "2.0.0", &["GHSA-braces", "GHSA-braces2", "MAL-braces"]), ("braces", "3.0.2", &["GHSA-braces3"])],
            "2026-10-18",
        );
        assert_eq!(raw, 7);
        let got: Vec<(&str, &[String], &[String])> = items.iter().map(|i| (i.id.as_str(), i.why.as_slice(), i.via.as_slice())).collect();
        assert_eq!(got.len(), 3, "{got:?}");
        assert_eq!(items[0].id, "MAL-braces");
        assert_eq!(items[0].why, vec!["no fixed version: replace or mitigate"]);
        assert_eq!(items[0].via, vec!["jest 29.0.0"]);
        assert_eq!(items[1].id, "GHSA-proxy");
        assert_eq!(items[1].why, vec!["high at runtime"]);
        assert_eq!(items[1].via, vec!["@react-router/serve 7.18.2"]);
        assert_eq!(items[2].id, "GHSA-pin");
        assert_eq!(items[2].why, vec!["fix blocked: the root declares 1.0.0"]);
        assert!(items[2].via.is_empty());
        let r = Report { checked: 0, queried: 7, raw, items, unused: vec![] };
        let l = lines(&r);
        assert!(l.iter().any(|x| x.starts_with("via @react-router/serve 7.18.2: high proxy-addr 2.0.7 → 2.0.8 · high at runtime")), "{l:?}");
        assert!(l.iter().any(|x| x.starts_with("pinned 1.0.0 (direct): moderate pinned 1.0.0 → 1.0.1")), "{l:?}");
        assert!(detail_lines(&r).contains(&"pinned 1.0.0 (direct):".to_string()));
    }

    #[test]
    fn a_moderate_shows_only_at_runtime_when_blocked_or_new_on_a_direct_dependency() {
        let docs = [("GHSA-new", doc(Some(Severity::Moderate), "2026-10-01T00:00:00Z", &[("npm", "proxy-addr", &["2.0.8"]), ("npm", "markdown-it", &["14.1.1"])], &[]))];
        // New on a transitive package, with an admitted fix: nothing to act on.
        let g = npm_lock(NPM_LOCK, ".", "package-lock.json");
        assert_eq!(run(g, &docs, &[("proxy-addr", "2.0.7", &["GHSA-new"])], "2026-10-18").1, vec![]);
        // New on a direct dependency: shown.
        let g = npm_lock(NPM_LOCK, ".", "package-lock.json");
        let items = run(g, &docs, &[("markdown-it", "14.1.0", &["GHSA-new"])], "2026-10-18").1;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].why, vec!["published 2026-10-01"]);
        // No fixed version anywhere, on a transitive package: a moderate nit.
        let docs = [("GHSA-nofix", doc(Some(Severity::Moderate), "2024-01-01T00:00:00Z", &[], &[]))];
        let g = npm_lock(NPM_LOCK, ".", "package-lock.json");
        assert_eq!(run(g, &docs, &[("proxy-addr", "2.0.7", &["GHSA-nofix"])], "2026-10-18").1, vec![]);
        // On a runtime direct dependency the code calls (n8n's showdown XSS): replace or mitigate.
        let g = npm_lock(NPM_LOCK, ".", "package-lock.json");
        let items = run(g, &docs, &[("markdown-it", "14.1.0", &["GHSA-nofix"])], "2026-10-18").1;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].why, vec!["no fixed version: replace or mitigate"]);
    }

    #[test]
    fn a_refused_fix_is_named_against_the_published_manifest() {
        // plate: apps/www (an application) and packages/excalidraw (published) both pin @excalidraw/excalidraw 0.18.0.
        let lock = r#"{"lockfileVersion": 3, "packages": {
            "": {"name": "root", "workspaces": ["apps/*", "packages/*"]},
            "apps/www": {"name": "www", "dependencies": {"pinned": "1.0.0"}},
            "packages/lib": {"name": "lib", "version": "1.0.0", "dependencies": {"pinned": "1.0.0"}},
            "node_modules/pinned": {"version": "1.0.0"}
        }}"#;
        let docs = [("GHSA-pin", doc(Some(Severity::High), "2024-01-01T00:00:00Z", &[("npm", "pinned", &["1.0.1"])], &[]))];
        let mut g = npm_lock(lock, ".", "package-lock.json");
        for n in &mut g.nodes {
            n.published = n.local.as_deref() == Some("packages/lib");
        }
        let items = run(g, &docs, &[("pinned", "1.0.0", &["GHSA-pin"])], "2026-10-18").1;
        assert_eq!(items.len(), 1);
        assert!(items[0].why.contains(&"fix blocked: packages/lib declares 1.0.0".to_string()), "{:?}", items[0].why);
    }

    #[test]
    fn one_line_per_dependency_worst_first_and_capped() {
        let item = |id: &str, name: &str, sev: Severity, fix: &str, via: &str| Item {
            id: id.into(),
            name: name.into(),
            version: "1.0.0".into(),
            severity: sev,
            summary: format!("{id} summary"),
            fix: Some(fix.into()),
            why: vec!["high at runtime".into()],
            via: if via.is_empty() { vec![] } else { vec![via.into()] },
        };
        let mut items = vec![item("A-1", "a", Severity::Critical, "1.0.1", "top 1.0.0"), item("A-2", "a", Severity::High, "1.0.3", "top 1.0.0"), item("B-1", "b", Severity::Moderate, "1.1.0", "top 1.0.0")];
        for k in 0..12 {
            items.push(item(&format!("C-{k:02}"), &format!("c{k:02}"), Severity::High, "2.0.0", ""));
        }
        items.sort_by(|a, b| b.severity.cmp(&a.severity).then(a.name.cmp(&b.name)).then(a.id.cmp(&b.id)));
        let l = lines(&Report { checked: 0, queried: 20, raw: 20, items, unused: vec![] });
        assert_eq!(l.len(), SHOWN_GROUPS + 1, "{l:?}");
        assert_eq!(l[0], "via top 1.0.0: 3 advisories (1 critical, 1 high, 1 moderate), worst critical a 1.0.0 → 1.0.1 (1.0.3 fixes all 2) · high at runtime · A-1 summary (https://osv.dev/vulnerability/A-1) · also b 1.0.0");
        assert!(l[1].starts_with("c00 1.0.0 (direct): high c00 1.0.0 → 2.0.0"), "{}", l[1]);
        assert_eq!(l[SHOWN_GROUPS], "and 3 more dependencies with 3 advisories (`unstale advisories` lists every one)");
    }

    #[test]
    fn an_unused_direct_dependency_reads_as_removable() {
        // bytedance/deer-flow: nuxt-og-image in a Next.js app's dependencies, named nowhere else, read as "high at
        // runtime" (its Vue subtree) and "fix blocked" (a major away); removing it clears all nine.
        let lock = r#"{"lockfileVersion": 3, "packages": {
            "": {"name": "app", "dependencies": {"og": "^5.1.0", "used": "1.0.0", "peer": "1.0.0", "next": "1.0.0"}, "devDependencies": {"eslint-plugin-x": "1.0.0"}},
            "node_modules/og": {"version": "5.1.0", "dependencies": {"vue": "^3.0.0"}},
            "node_modules/vue": {"version": "3.5.0"},
            "node_modules/used": {"version": "1.0.0"},
            "node_modules/peer": {"version": "1.0.0"},
            "node_modules/next": {"version": "1.0.0", "peerDependencies": {"peer": "1.0.0"}},
            "node_modules/eslint-plugin-x": {"version": "1.0.0", "dev": true}}}"#;
        let g = npm_lock(lock, ".", "package-lock.json");
        let it = |id: &str, name: &str, version: &str, via: &[&str], why: &[&str]| Item {
            id: id.into(),
            name: name.into(),
            version: version.into(),
            severity: Severity::High,
            summary: "s".into(),
            fix: Some("9.0.0".into()),
            why: why.iter().map(|w| w.to_string()).collect(),
            via: via.iter().map(|v| v.to_string()).collect(),
        };
        let items = vec![
            it("V-1", "vue", "3.5.0", &["og 5.1.0"], &["high at runtime", "published 2026-10-05"]),
            it("O-1", "og", "5.1.0", &[], &["high at runtime", "fix blocked: the root declares ^5.1.0"]),
            it("U-1", "used", "1.0.0", &[], &["high at runtime"]),
            it("P-1", "peer", "1.0.0", &[], &["high at runtime"]),
            it("E-1", "eslint-plugin-x", "1.0.0", &[], &["no fixed version: replace or mitigate"]),
        ];
        // `named` sees every candidate but the ones a package requires (peer) or only development declares.
        let asked = std::cell::RefCell::new(vec![]);
        let unused = removable(&[g], &items, |names| {
            asked.borrow_mut().extend(names.iter().map(|n| n.to_string()));
            names.iter().filter(|n| **n == "used").map(|n| n.to_string()).collect()
        });
        assert_eq!(asked.into_inner(), vec!["og", "used"]);
        assert_eq!(unused, vec!["og 5.1.0"]);
        let l = lines(&Report { checked: 0, queried: 7, raw: 5, items, unused });
        assert!(l.contains(&"via og 5.1.0: high vue 3.5.0 → 9.0.0 · unused: removing og clears 2 advisories; published 2026-10-05 · s (https://osv.dev/vulnerability/V-1)".to_string()), "{l:?}");
        assert!(l.contains(&"og 5.1.0 (direct): high og 5.1.0 → 9.0.0 · unused: removing og clears 2 advisories · s (https://osv.dev/vulnerability/O-1)".to_string()), "{l:?}");
        assert!(l.iter().any(|x| x.starts_with("used 1.0.0 (direct): high used 1.0.0 → 9.0.0 · high at runtime")), "{l:?}");
    }

    #[test]
    fn a_package_json_names_a_package_outside_its_dependency_maps() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("package.json"), r#"{"scripts": {"serve": "sirv build"}, "dependencies": {"og": "1", "sirv": "1", "cmd": "1", "lib": "1"}}"#).unwrap();
        std::fs::write(d.path().join("Dockerfile"), "RUN npx cmd --port 3000\n").unwrap();
        std::fs::create_dir(d.path().join("src")).unwrap();
        std::fs::write(d.path().join("src/a.ts"), "import x from 'lib/sub';\n").unwrap();
        let got = named_in(d.path(), &["og", "sirv", "cmd", "lib"]);
        assert_eq!(got, ["cmd", "lib", "sirv"].iter().map(|s| s.to_string()).collect());
    }

    #[test]
    fn fresh_advisories_show_and_aliases_count_once() {
        let g = npm_lock(NPM_LOCK, ".", "package-lock.json");
        let docs = [
            ("GHSA-md", doc(Some(Severity::Low), "2026-10-01T00:00:00Z", &[("npm", "markdown-it", &["14.1.1"])], &["CVE-1"])),
            ("OTHER-md", doc(Some(Severity::Moderate), "2026-10-01T00:00:00Z", &[("npm", "markdown-it", &["14.1.1"])], &["CVE-1"])),
        ];
        let (raw, items) = run(g, &docs, &[("markdown-it", "14.1.0", &["OTHER-md", "GHSA-md"])], "2026-10-18");
        assert_eq!(raw, 1);
        assert_eq!(items.len(), 1);
        assert_eq!((items[0].id.as_str(), items[0].severity), ("GHSA-md", Severity::Moderate));
        assert_eq!(items[0].why, vec!["published 2026-10-01"]);
        // Past the window, the same moderate runtime advisory with an admitted fix is a nit.
        let g = npm_lock(NPM_LOCK, ".", "package-lock.json");
        assert_eq!(run(g, &docs, &[("markdown-it", "14.1.0", &["GHSA-md"])], "2027-01-18").1, vec![]);
    }

    #[test]
    fn pnpm_v9_graph_with_importers_snapshots_and_links() {
        let text = "---\nlockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      pnpm:\n        specifier: 11.0.0\n        version: 11.0.0\n---\nlockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    dependencies:\n      markdown-it:\n        specifier: ^14.1.0\n        version: 14.2.0\n      '@kbn/ui':\n        specifier: link:packages/ui\n        version: link:packages/ui\n    devDependencies:\n      jest:\n        specifier: ^29\n        version: 29.0.0(@types/node@20.0.0)\n\n  packages/ui:\n    dependencies:\n      maplibre-gl:\n        specifier: 5.0.0\n        version: 5.0.0\n\npackages:\n\n  markdown-it@14.2.0:\n    resolution: {integrity: sha512-x}\n\n  braces@3.0.2:\n    resolution: {integrity: sha512-y, tarball: https://npm.acme.internal/braces-3.0.2.tgz}\n\nsnapshots:\n\n  markdown-it@14.2.0:\n    dependencies:\n      linkify-it: 5.0.2\n      string-width-cjs: string-width@4.2.3\n\n  linkify-it@5.0.2: {}\n\n  jest@29.0.0(@types/node@20.0.0):\n    dependencies:\n      braces: 3.0.2\n\n  braces@3.0.2: {}\n\n  maplibre-gl@5.0.0: {}\n";
        let g = pnpm_lock(text, ".", "pnpm-lock.yaml");
        let p = g.packages();
        assert!(!p.contains(&("pnpm".into(), "11.0.0".into())), "the package manager's own lock is not the project's");
        assert!(!p.contains(&("braces".into(), "3.0.2".into())), "a tarball outside the registry is never sent");
        for (n, v) in [("markdown-it", "14.2.0"), ("linkify-it", "5.0.2"), ("string-width", "4.2.3"), ("jest", "29.0.0"), ("maplibre-gl", "5.0.0")] {
            assert!(p.contains(&(n.into(), v.into())), "{n} {p:?}");
        }
        let docs = [
            ("GHSA-ml", doc(Some(Severity::Critical), "2025-01-01T00:00:00Z", &[("npm", "maplibre-gl", &["5.0.1"])], &[])),
            ("GHSA-li", doc(Some(Severity::High), "2025-01-01T00:00:00Z", &[("npm", "linkify-it", &["5.0.3"])], &[])),
            ("GHSA-br", doc(Some(Severity::Low), "2026-10-10T00:00:00Z", &[], &[])),
        ];
        let (raw, items) = run(g, &docs, &[("maplibre-gl", "5.0.0", &["GHSA-ml"]), ("linkify-it", "5.0.2", &["GHSA-li"]), ("braces", "3.0.2", &["GHSA-br"])], "2026-10-18");
        assert_eq!(raw, 3);
        let ids: Vec<(&str, Vec<String>, Vec<String>)> = items.iter().map(|i| (i.id.as_str(), i.why.clone(), i.via.clone())).collect();
        assert_eq!(
            ids,
            vec![
                ("GHSA-ml", vec!["critical at runtime".into(), "fix blocked: packages/ui declares 5.0.0".into()], vec![]),
                ("GHSA-li", vec!["high at runtime".into()], vec!["markdown-it 14.2.0".into()]),
            ],
            "a workspace member's dependency is direct and runtime through the link; dev-only low is dropped"
        );
    }

    #[test]
    fn bun_lock_graph_with_workspaces_nested_copies_aliases_and_catalogs() {
        // opencode's shape: JSONC with trailing commas; `packages/ui` has its own markdown-it under its package name,
        // the root's is hoisted; `catalog:` resolves through the lockfile's catalog copy; an npm alias installs its
        // target; a git dependency is never sent.
        let text = r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": { "name": "root", "devDependencies": { "jest": "^29", }, },
    "packages/ui": {
      "name": "@acme/ui",
      "dependencies": { "markdown-it": "catalog:", "sw": "npm:string-width@4.2.3", "gh": "github:o/gh", },
    },
  },
  "catalog": { "markdown-it": "^13.0.2", },
  "packages": {
    "@acme/ui": ["@acme/ui@workspace:packages/ui"],
    "gh": ["gh@github:o/gh#abc", {}, "o-gh-abc"],
    "jest": ["jest@29.0.0", "", { "dependencies": { "markdown-it": "^14.0.0", "braces": "^3.0.0" } }, "sha512-j"],
    "markdown-it": ["markdown-it@14.2.0", "", { "dependencies": { "linkify-it": "^5.0.0" } }, "sha512-m"],
    "linkify-it": ["linkify-it@5.0.2", "", {}, "sha512-l"],
    "braces": ["braces@3.0.2", "https://npm.acme.internal/braces-3.0.2.tgz", {}, "sha512-b"],
    "sw": ["string-width@4.2.3", "", {}, "sha512-s"],
    "@acme/ui/markdown-it": ["markdown-it@13.0.2", "", { "dependencies": { "linkify-it": "^4.0.0" } }, "sha512-m13"],
    "@acme/ui/markdown-it/linkify-it": ["linkify-it@4.0.1", "", {}, "sha512-l4"],
  }
}
"#;
        let g = bun_lock(text, ".", "bun.lock");
        let p = g.packages();
        for (n, v) in [("markdown-it", "14.2.0"), ("markdown-it", "13.0.2"), ("linkify-it", "5.0.2"), ("linkify-it", "4.0.1"), ("string-width", "4.2.3"), ("jest", "29.0.0")] {
            assert!(p.contains(&(n.into(), v.into())), "{n} {v} {p:?}");
        }
        assert!(!p.iter().any(|(n, _)| n == "braces" || n == "gh" || n == "sw"), "a private registry's or git package is never sent; an alias is its target: {p:?}");
        assert!(g.direct().contains(&("markdown-it".into(), "13.0.2".into())), "the workspace's own copy is its direct dependency");
        let docs = [
            ("GHSA-md", doc(Some(Severity::Moderate), "2024-01-01T00:00:00Z", &[("npm", "markdown-it", &["14.3.1"])], &[])),
            ("GHSA-li", doc(Some(Severity::High), "2025-01-01T00:00:00Z", &[("npm", "linkify-it", &["4.0.2"])], &[])),
        ];
        let items = run(g, &docs, &[("markdown-it", "13.0.2", &["GHSA-md"]), ("linkify-it", "4.0.1", &["GHSA-li"])], "2026-10-18").1;
        let got: Vec<(&str, Vec<String>, Vec<String>)> = items.iter().map(|i| (i.id.as_str(), i.why.clone(), i.via.clone())).collect();
        assert_eq!(
            got,
            vec![
                ("GHSA-li", vec!["high at runtime".into()], vec!["markdown-it 13.0.2".into()]),
                ("GHSA-md", vec!["fix blocked: packages/ui declares ^13.0.2".into()], vec![]),
            ],
            "the transitive copy under the workspace's markdown-it, and the catalog range refusing the direct fix"
        );
    }

    #[test]
    fn a_pnpm_catalog_specifier_reads_as_its_catalog_range() {
        // n8n: `markdown-it: catalog:` with the default catalog at ^13.0.2 refuses the 14.3.1 fix.
        let text = "lockfileVersion: '9.0'\n\ncatalogs:\n  default:\n    markdown-it:\n      specifier: ^13.0.2\n      version: 13.0.2\n\nimporters:\n\n  packages/ui:\n    dependencies:\n      markdown-it:\n        specifier: 'catalog:'\n        version: 13.0.2\n\npackages:\n\n  markdown-it@13.0.2:\n    resolution: {integrity: sha512-x}\n\nsnapshots:\n\n  markdown-it@13.0.2: {}\n";
        let g = pnpm_lock(text, ".", "pnpm-lock.yaml");
        let docs = [("GHSA-md", doc(Some(Severity::Moderate), "2024-01-01T00:00:00Z", &[("npm", "markdown-it", &["14.3.1"])], &[]))];
        let items = run(g, &docs, &[("markdown-it", "13.0.2", &["GHSA-md"])], "2026-10-18").1;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].why, vec!["fix blocked: packages/ui declares ^13.0.2"]);
    }

    #[test]
    fn uv_and_yarn_graphs() {
        let uv = "version = 1\n\n[[package]]\nname = \"locust\"\nversion = \"2.0\"\nsource = { editable = \".\" }\ndependencies = [{ name = \"requests\" }]\n\n[package.dev-dependencies]\ndev = [{ name = \"pytest\" }]\n\n[package.metadata]\nrequires-dist = [{ name = \"requests\", specifier = \">=2.32\" }]\n\n[[package]]\nname = \"requests\"\nversion = \"2.32.0\"\nsource = { registry = \"https://pypi.org/simple\" }\ndependencies = [{ name = \"urllib3\" }]\n\n[[package]]\nname = \"urllib3\"\nversion = \"2.2.1\"\nsource = { registry = \"https://pypi.org/simple\" }\n\n[[package]]\nname = \"pytest\"\nversion = \"8.0.0\"\nsource = { registry = \"https://pypi.org/simple\" }\n";
        let g = uv_lock(uv, ".", "uv.lock");
        let docs = [("GHSA-u3", doc(Some(Severity::High), "2025-06-01T00:00:00Z", &[("PyPI", "urllib3", &["2.5.0"])], &["PYSEC-1"])), ("PYSEC-1", doc(None, "2025-06-01T00:00:00Z", &[("PyPI", "urllib3", &["2.5.0"])], &["GHSA-u3"]))];
        let (raw, items) = run(g, &docs, &[("urllib3", "2.2.1", &["PYSEC-1", "GHSA-u3"])], "2026-10-18");
        assert_eq!(raw, 1);
        assert_eq!((items[0].id.as_str(), items[0].via.clone(), items[0].why.clone()), ("GHSA-u3", vec!["requests 2.32.0".to_string()], vec!["high at runtime".to_string()]));

        // The project's own extra (`docs`) is development, as the upgrade classifier reads it; an extra of a registry
        // package the runtime asks for (`requests[socks]`) stays runtime.
        let uv = "version = 1\n\n[[package]]\nname = \"app\"\nversion = \"1.0\"\nsource = { editable = \".\" }\ndependencies = [{ name = \"requests\" }]\n\n[package.optional-dependencies]\ndocs = [{ name = \"sphinx\" }]\n\n[[package]]\nname = \"requests\"\nversion = \"2.32.0\"\nsource = { registry = \"https://pypi.org/simple\" }\n\n[package.optional-dependencies]\nsocks = [{ name = \"pysocks\" }]\n\n[[package]]\nname = \"sphinx\"\nversion = \"9.0.4\"\nsource = { registry = \"https://pypi.org/simple\" }\ndependencies = [{ name = \"certifi\" }]\n\n[[package]]\nname = \"certifi\"\nversion = \"2026.7.22\"\nsource = { registry = \"https://pypi.org/simple\" }\n\n[[package]]\nname = \"pysocks\"\nversion = \"1.7.0\"\nsource = { registry = \"https://pypi.org/simple\" }\n";
        let docs = [
            ("GHSA-c", doc(Some(Severity::High), "2026-10-20T00:00:00Z", &[("PyPI", "certifi", &["2026.10.19"])], &[])),
            ("GHSA-s", doc(Some(Severity::High), "2026-10-20T00:00:00Z", &[("PyPI", "pysocks", &["1.7.1"])], &[])),
        ];
        let (raw, items) = run(uv_lock(uv, ".", "uv.lock"), &docs, &[("certifi", "2026.7.22", &["GHSA-c"]), ("pysocks", "1.7.0", &["GHSA-s"])], "2026-10-21");
        assert_eq!(raw, 2);
        assert_eq!(items.iter().map(|i| (i.id.as_str(), i.why.iter().any(|w| w.ends_with(" at runtime")))).collect::<Vec<_>>(), vec![("GHSA-s", true)], "{items:?}");

        let yarn = "# yarn lockfile v1\n\n\"left-pad@^1.0.0\", left-pad@^1.1.0:\n  version \"1.1.0\"\n  dependencies:\n    tiny \"~1.0.0\"\n\ntiny@~1.0.0:\n  version \"1.0.0\"\n";
        let m = vec![(".".to_string(), serde_json::json!({"name": "app", "dependencies": {"left-pad": "^1.0.0"}}))];
        let g = yarn_lock(yarn, "yarn.lock", &m);
        // tiny's parent range ~1.0.0 refuses the only fix, 1.1.0.
        let docs = [("GHSA-t", doc(Some(Severity::Moderate), "2024-01-01T00:00:00Z", &[("npm", "tiny", &["1.1.0"])], &[]))];
        let (_, items) = run(g, &docs, &[("tiny", "1.0.0", &["GHSA-t"])], "2026-10-18");
        assert_eq!(items[0].why, vec!["fix blocked: left-pad 1.1.0 requires ~1.0.0"]);
        assert_eq!(items[0].via, vec!["left-pad 1.1.0"]);
    }

    /// jupyterlab: `"ws@npm:^8.11.0, ws@npm:~8.17.1"`, one entry for the direct range and a dev tool's. The entry splits on
    /// an update: only when every requester on the runtime path refuses the fix is it blocked.
    #[test]
    fn a_merged_entry_blocks_a_fix_only_when_every_runtime_requester_refuses_it() {
        let yarn = "# yarn lockfile v1\n\nws@^8.11.0, ws@~8.17.1:\n  version \"8.17.1\"\n\nengine@^6.0.0:\n  version \"6.6.4\"\n  dependencies:\n    ws \"~8.17.1\"\n";
        let eval = |manifest: serde_json::Value| {
            let g = yarn_lock(yarn, "yarn.lock", &[(".".to_string(), manifest)]);
            let docs = [("GHSA-w", doc(Some(Severity::High), "2024-01-01T00:00:00Z", &[("npm", "ws", &["8.21.0"])], &[]))];
            run(g, &docs, &[("ws", "8.17.1", &["GHSA-w"])], "2026-10-18").1
        };
        let items = eval(serde_json::json!({"name": "app", "dependencies": {"ws": "^8.11.0"}, "devDependencies": {"engine": "^6.0.0"}}));
        assert!(!items[0].why.iter().any(|w| w.starts_with("fix blocked")), "{:?}", items[0].why);
        // The direct range admits it even with the other requester on the runtime path too: the entry still splits.
        let items = eval(serde_json::json!({"name": "app", "dependencies": {"ws": "^8.11.0", "engine": "^6.0.0"}}));
        assert!(!items[0].why.iter().any(|w| w.starts_with("fix blocked")), "{:?}", items[0].why);
        // The only runtime requester refuses it; a dev range admitting it does not move the runtime copy.
        let items = eval(serde_json::json!({"name": "app", "dependencies": {"engine": "^6.0.0"}, "devDependencies": {"ws": "^8.11.0"}}));
        assert!(items[0].why.contains(&"fix blocked: engine 6.6.4 requires ~8.17.1".to_string()), "{:?}", items[0].why);
    }

    #[test]
    fn a_range_scoped_override_blocks_no_fix_outside_its_range() {
        // lobehub: `'zod@^4': 4.6.5` beside a zod 3.25.76 its parents declare. The override says nothing about zod 3;
        // the parent's range is what refuses a 4.x fix. A fix on the installed major comes first when there is one.
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("pnpm-workspace.yaml"), "overrides:\n  'zod@^4': 4.6.5\n").unwrap();
        std::fs::write(d.path().join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();
        let lock = crate::stack::Lock::read_all(d.path()).pop().unwrap();
        let yarn = "# yarn lockfile v1\n\nsdk@^1.0.0:\n  version \"1.0.0\"\n  dependencies:\n    zod \"^3.25.0\"\n\nzod@^3.25.0:\n  version \"3.25.76\"\n";
        let m = vec![(".".to_string(), serde_json::json!({"name": "app", "dependencies": {"sdk": "^1.0.0"}}))];
        let eval = |fixes: &[&str]| {
            let g = yarn_lock(yarn, "yarn.lock", &m);
            let matches = [(("npm".to_string(), "zod".to_string(), "3.25.76".to_string()), vec!["GHSA-z".to_string()])].into_iter().collect();
            let docs = [("GHSA-z".to_string(), doc(Some(Severity::High), "2026-10-01T00:00:00Z", &[("npm", "zod", fixes)], &[]))].into_iter().collect();
            evaluate(&[g], &matches, &docs, |_, n, v| lock.override_values(n, v), util::parse_date("2026-10-28").unwrap()).1
        };
        let items = eval(&["4.6.6"]);
        assert_eq!(items[0].fix.as_deref(), Some("4.6.6"));
        assert!(items[0].why.contains(&"fix blocked: sdk 1.0.0 requires ^3.25.0".to_string()), "{:?}", items[0].why);
        assert!(!items[0].why.iter().any(|w| w.contains("overrides")), "{:?}", items[0].why);
        let items = eval(&["3.25.80", "4.6.6"]);
        assert_eq!(items[0].fix.as_deref(), Some("3.25.80"), "the fix within the installed major");
        assert!(!items[0].why.iter().any(|w| w.starts_with("fix blocked")), "{:?}", items[0].why);
    }

    /// react/react: Yarn v1 `alias@npm:real@range` entries install `real`; the alias names (squatted malware on npm)
    /// were looked up in OSV. The real package is queried and is the direct dependency.
    #[test]
    fn a_yarn_alias_entry_is_the_package_it_installs() {
        let yarn = "# yarn lockfile v1\n\n\"eslint-plugin-react-hooks-published@npm:eslint-plugin-react-hooks@^5.2.0\":\n  version \"5.2.0\"\n  resolved \"https://registry.yarnpkg.com/eslint-plugin-react-hooks/-/eslint-plugin-react-hooks-5.2.0.tgz\"\n\n\"eslint-v7@npm:eslint@^7.7.0\", eslint@^7.7.0:\n  version \"7.32.0\"\n\n\"@scope/old@npm:@scope/pkg@1.0.0\":\n  version \"1.0.0\"\n\ngit-dep@git+ssh://git@github.com/o/r.git:\n  version \"0.1.0\"\n\nbare@npm:noop:\n  version \"1.0.0\"\n  resolved \"https://registry.yarnpkg.com/noop/-/noop-1.0.0.tgz#abc\"\n";
        let m = vec![(".".to_string(), serde_json::json!({"name": "app", "devDependencies": {"eslint-plugin-react-hooks-published": "npm:eslint-plugin-react-hooks@^5.2.0", "eslint": "^7.7.0", "@scope/old": "npm:@scope/pkg@1.0.0"}}))];
        let g = yarn_lock(yarn, "yarn.lock", &m);
        let names: BTreeSet<String> = g.packages().into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["@scope/pkg", "eslint", "eslint-plugin-react-hooks", "git-dep", "noop"].map(String::from).into(), "{names:?}");
        let private = "# yarn lockfile v1\n\nown@npm:corp-own:\n  version \"1.0.0\"\n  resolved \"https://npm.corp.internal/corp-own/-/corp-own-1.0.0.tgz\"\n";
        assert!(yarn_lock(private, "yarn.lock", &[]).packages().is_empty(), "a private tarball's package is never queried");
        assert_eq!(tarball_package("https://r.example/api/npm/%40corp/ui/-/ui-1.0.0.tgz").as_deref(), Some("@corp/ui"));
        // Berry: the resolution names the package an `npm:` alias with no version installs.
        let berry = "__metadata:\n  version: 8\n\n\"@types/wordpress__block-editor@npm:noop-package\":\n  version: 1.0.0\n  resolution: \"noop-package@npm:1.0.0\"\n\n\"lodash@npm:^4.17.23\":\n  version: 4.18.1\n  resolution: \"lodash@npm:4.18.1\"\n";
        let names: BTreeSet<String> = yarn_lock(berry, "yarn.lock", &[]).packages().into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["lodash", "noop-package"].map(String::from).into());
        let direct: BTreeSet<String> = g.direct().into_iter().map(|(n, _)| n).collect();
        assert_eq!(direct, ["@scope/pkg", "eslint", "eslint-plugin-react-hooks"].map(String::from).into());
    }

    #[test]
    fn a_ci_manifests_dependencies_are_not_runtime() {
        let g = npm_lock(NPM_LOCK, ".buildkite", ".buildkite/package-lock.json");
        let docs = [("GHSA-proxy", doc(Some(Severity::High), "2025-01-01T00:00:00Z", &[("npm", "proxy-addr", &["2.0.8"])], &[]))];
        assert_eq!(run(g, &docs, &[("proxy-addr", "2.0.7", &["GHSA-proxy"])], "2026-10-18").1, vec![], "high, fix admitted, old, and only a CI script runs it");
    }

    /// sveltejs/kit: OSV's CVE-2026-39363 lists `vite` with only a `GIT` range (extracted releases 8.0.0 to 8.0.5),
    /// and CVE-2025-58751 lists `sirv` with a `GIT` range and no releases at all. Neither affects every version.
    #[test]
    fn a_git_only_entry_affects_only_its_extracted_release_spans() {
        let rec = |events: serde_json::Value| serde_json::json!({"id": "CVE-1", "modified": "m", "database_specific": {"severity": "HIGH"},
            "affected": [{"package": {"ecosystem": "npm", "name": "proxy-addr"}, "ranges": [{"type": "GIT", "repo": "r", "events": [{"introduced": "0"}, {"fixed": "f0113f3f"}], "database_specific": {"extracted_events": events}}]}]});
        let g = npm_lock(NPM_LOCK, ".", "package-lock.json");
        let outside = read_osv(&rec(serde_json::json!([{"introduced": "1.0.0"}, {"fixed": "1.0.5"}, {"introduced": "2.1.0"}, {"fixed": "2.1.2"}])));
        assert_eq!(outside.fixed, vec![("npm".to_string(), "proxy-addr".to_string(), vec!["1.0.5".to_string(), "2.1.2".to_string()])]);
        assert_eq!(run(npm_lock(NPM_LOCK, ".", "package-lock.json"), &[("CVE-1", outside)], &[("proxy-addr", "2.0.7", &["CVE-1"])], "2026-10-18"), (0, vec![]));
        let commits_only = read_osv(&rec(serde_json::json!([])));
        assert_eq!(run(npm_lock(NPM_LOCK, ".", "package-lock.json"), &[("CVE-1", commits_only)], &[("proxy-addr", "2.0.7", &["CVE-1"])], "2026-10-18"), (0, vec![]));
        // Inside a span: shown, with the span's fixed release, never "no fixed version".
        let inside = read_osv(&rec(serde_json::json!([{"introduced": "2.0.0"}, {"fixed": "2.0.8"}])));
        let (_, items) = run(g, &[("CVE-1", inside)], &[("proxy-addr", "2.0.7", &["CVE-1"])], "2026-10-18");
        assert_eq!(items[0].fix.as_deref(), Some("2.0.8"), "{items:?}");
        // A package-less record, extracted events as `range` items, one range per repository.
        let d = read_osv(&serde_json::json!({"id": "CVE-2", "modified": "m", "affected": [{"ranges": [
            {"type": "GIT", "repo": "https://github.com/lukeed/sirv", "events": [], "database_specific": {"extracted_events": [{"source": "REFERENCES_COMMIT", "range": [{"fixed": "f0113f3f"}]}]}},
            {"type": "GIT", "repo": "https://github.com/vitejs/vite.git", "events": [], "database_specific": {"extracted_events": [{"range": [{"introduced": "8.0.0"}, {"fixed": "8.0.5"}]}, {"range": [{"introduced": "7.0.0"}, {"fixed": "7.3.2"}]}]}}]}]}));
        assert_eq!(d.fixed, vec![(String::new(), String::new(), vec!["8.0.5".to_string(), "7.3.2".to_string()])]);
        let spans = |repo: &str| d.git_only.iter().filter(|(_, k, _)| *k == repo_key(repo)).flat_map(|(_, _, s)| s.clone()).collect::<Vec<_>>();
        assert!(spans("git+https://github.com/lukeed/sirv").is_empty());
        let vite = spans("https://github.com/vitejs/vite");
        assert!(in_git_spans("npm", &util::parse_version("8.0.4").unwrap(), &vite));
        assert!(!in_git_spans("npm", &util::parse_version("8.3.0").unwrap(), &vite));
        assert!(!in_git_spans("npm", &util::parse_version("6.9.0").unwrap(), &vite));
    }

    /// ueberdosis/tiptap: lib0's CVE-2026-102360 has one range `introduced 0`, `last_affected 1.0.0-rc.32` over two
    /// release lines, and its text says "patched in version 0.2.118 and 1.0.0-rc.33": 0.2.117 has a fix on its line.
    #[test]
    fn a_fix_stated_in_the_text_counts_on_the_installed_line() {
        assert_eq!(stated_fixed("Unbounded read.\n\nThis is patched in version 0.2.118 and 1.0.0-rc.33. Upgrade soon."), vec!["0.2.118", "1.0.0-rc.33"]);
        assert!(stated_fixed("Affects 1.2.3 and later. No patch is available.").is_empty());
        assert_eq!(stated_fixed("The decoder in `readFromDataView` in lib0 before 0.2.119 can read past its view."), vec!["0.2.119"]);
        let g = npm_lock(NPM_LOCK, ".", "package-lock.json");
        let mut d = doc(Some(Severity::High), "2025-01-01T00:00:00Z", &[], &[]);
        d.stated_fixed = vec!["2.0.8".into(), "3.0.0-rc.1".into()];
        let (_, items) = run(g, &[("GHSA-proxy", d.clone())], &[("proxy-addr", "2.0.7", &["GHSA-proxy"])], "2026-10-18");
        assert_eq!(items.len(), 1);
        assert!(!items[0].why.iter().any(|w| w.starts_with("no fixed version")), "{:?}", items[0].why);
        assert_eq!(items[0].fix.as_ref().map(|v| v.to_string()), Some("2.0.8".to_string()));
        // Only another line's release stated: still no fix for this one.
        d.stated_fixed = vec!["3.0.1".into()];
        let g = npm_lock(NPM_LOCK, ".", "package-lock.json");
        let (_, items) = run(g, &[("GHSA-proxy", d)], &[("proxy-addr", "2.0.7", &["GHSA-proxy"])], "2026-10-18");
        assert!(items[0].why.iter().any(|w| w.starts_with("no fixed version")), "{:?}", items[0].why);
    }

    #[test]
    fn osv_records_are_read() {
        let v = serde_json::json!({"id": "GHSA-x", "modified": "2026-01-02T00:00:00Z", "published": "2026-01-01T00:00:00Z", "summary": "Bad\nthing", "aliases": ["CVE-1"],
            "database_specific": {"severity": "HIGH"},
            "affected": [{"package": {"ecosystem": "npm", "name": "a"}, "ranges": [{"type": "SEMVER", "events": [{"introduced": "0"}, {"fixed": "1.2.3"}]}]}]});
        let d = read_osv(&v);
        assert_eq!(d.severity, Some(Severity::High));
        assert_eq!(d.fixed, vec![("npm".into(), "a".into(), vec!["1.2.3".into()])]);
        assert_eq!(read_osv(&serde_json::json!({"id": "MAL-2026-1", "modified": "m"})).severity, Some(Severity::Critical));
    }

    #[test]
    fn requests_are_batched_cached_and_outputs_read_the_cache() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("package.json"), r#"{"name": "app", "dependencies": {"@react-router/serve": "7.18.2"}}"#).unwrap();
        std::fs::write(d.path().join("package-lock.json"), NPM_LOCK).unwrap();
        std::fs::write(d.path().join(".npmrc"), "@corp:registry=https://npm.corp.example/\n").unwrap();
        let st = crate::stack::detect(d.path()).unwrap();
        let names: BTreeSet<String> = graphs(d.path(), &st).iter().flat_map(|g| g.packages()).map(|p| p.0).collect();
        assert!(!names.contains("@corp/tool") && !names.contains("@acme/secret") && names.contains("proxy-addr"), "{names:?}");
        let cache = tempfile::tempdir().unwrap();
        let posts = std::sync::Mutex::new(0);
        let post = |b: &Value| {
            *posts.lock().unwrap() += 1;
            let qs = b["queries"].as_array().unwrap();
            Some(serde_json::json!({"results": qs.iter().map(|q| if q["package"]["name"] == "proxy-addr" { serde_json::json!({"vulns": [{"id": "GHSA-p", "modified": "m1"}]}) } else { serde_json::json!({}) }).collect::<Vec<_>>()}))
        };
        let get = |id: &str| Some(serde_json::json!({"id": id, "modified": "m1", "published": "2020-01-01T00:00:00Z", "summary": "proxy", "database_specific": {"severity": "HIGH"}, "affected": [{"package": {"ecosystem": "npm", "name": "proxy-addr"}, "ranges": [{"events": [{"introduced": "0"}, {"fixed": "2.0.8"}]}]}]}));
        assert_eq!(report(cache.path(), d.path()), None);
        assert_eq!(refresh_with(cache.path(), d.path(), &st, 1_000_000, post, get, |_| None, |_, _, _| None), 2, "one batch, one record");
        let r = report(cache.path(), d.path()).unwrap();
        assert_eq!((r.queried, r.raw, r.items.len()), (8, 1, 1), "the private and the .npmrc-scoped packages are not queried");
        assert_eq!(refresh_with(cache.path(), d.path(), &st, 1_000_000 + 3600, post, get, |_| None, |_, _, _| None), 0, "fresh: nothing asked");
        assert_eq!(refresh_with(cache.path(), d.path(), &st, 1_000_000 + FRESH_SECS, post, |_| None, |_| None, |_, _, _| None), 1, "the batch again; the record is cached at its revision");
        assert_eq!(*posts.lock().unwrap(), 2);
        assert_eq!(report(cache.path(), d.path()).unwrap().items.len(), 1);
    }

    #[test]
    fn a_cve_record_on_a_direct_dependencys_repository_is_matched_when_it_names_the_package() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("package.json"), r#"{"name": "app", "dependencies": {"@react-router/serve": "7.18.2"}}"#).unwrap();
        std::fs::write(d.path().join("package-lock.json"), NPM_LOCK).unwrap();
        let st = crate::stack::detect(d.path()).unwrap();
        let cache = tempfile::tempdir().unwrap();
        let repo = "https://github.com/remix-run/react-router";
        let post = |b: &Value| {
            let qs = b["queries"].as_array().unwrap();
            Some(serde_json::json!({"results": qs.iter().map(|q| if q["package"]["ecosystem"] == "GIT" && q["package"]["name"] == repo && q["version"] == "7.18.2" {
                serde_json::json!({"vulns": [{"id": "CVE-g", "modified": "m"}, {"id": "CVE-o", "modified": "m"}, {"id": "GHSA-n", "modified": "m"}]})
            } else { serde_json::json!({}) }).collect::<Vec<_>>()}))
        };
        let git = |summary: &str| serde_json::json!([{"ranges": [{"type": "GIT", "repo": repo, "events": [{"introduced": "abc"}, {"fixed": "def"}], "database_specific": {"extracted_events": [{"introduced": "7.0.0"}, {"fixed": "7.19.0"}]}}]}]).as_array().cloned().map(|a| (summary.to_string(), a)).unwrap();
        let get = |id: &str| {
            let (summary, affected) = match id {
                "CVE-g" => git("@react-router/serve: path traversal in static serving"),
                "CVE-o" => git("@react-router/dev: dev server origin check"),
                // A reviewed record of another package in the same repository: its package query decides it.
                _ => ("react-router: x".to_string(), vec![serde_json::json!({"package": {"ecosystem": "npm", "name": "react-router"}, "ranges": [{"type": "SEMVER", "events": [{"introduced": "0"}, {"fixed": "7.20.0"}]}]})]),
            };
            Some(serde_json::json!({"id": id, "modified": "m", "published": "2020-01-01T00:00:00Z", "summary": summary, "affected": affected,
                "severity": [{"type": "CVSS_V3", "score": "CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:N/I:N/A:H"}]}))
        };
        refresh_with(cache.path(), d.path(), &st, 1_000_000, post, get, |_| None, |eco, name, _| (eco == "npm" && name == "@react-router/serve").then(|| repo.to_string()));
        let r = report(cache.path(), d.path()).unwrap();
        assert_eq!(r.items.iter().map(|it| (it.id.as_str(), it.name.as_str(), it.severity, it.fix.as_deref())).collect::<Vec<_>>(), vec![("CVE-g", "@react-router/serve", Severity::High, Some("7.19.0"))]);
        assert_eq!(r.queried, 9, "the repository query is not a locked package version");
    }

    #[test]
    fn a_cvss_vector_places_an_unrated_record() {
        assert_eq!(cvss_severity("CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:N/I:N/A:H"), Some(Severity::High), "7.5");
        assert_eq!(cvss_severity("CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:H"), Some(Severity::Critical), "9.8");
        assert_eq!(cvss_severity("CVSS:3.1/AV:N/AC:L/PR:N/UI:R/S:C/C:L/I:L/A:N"), Some(Severity::Moderate), "6.1");
        assert_eq!(cvss_severity("CVSS:3.1/AV:L/AC:H/PR:H/UI:R/S:U/C:L/I:N/A:N"), Some(Severity::Low), "1.8");
        assert_eq!(cvss_severity("CVSS:4.0/AV:N/AC:L/AT:N/PR:N/UI:P/VC:H/VI:L/VA:N/SC:N/SI:N/SA:N"), Some(Severity::High));
        assert_eq!(cvss_severity("AV:N/AC:L/Au:N/C:P/I:P/A:P"), None, "CVSS v2 is not read");
    }
}

/// A live measurement against OSV: `UNSTALE_OSV_LIVE=<repo> UNSTALE_OSV_CACHE=<dir> cargo test live_osv -- --ignored --nocapture`.
#[cfg(test)]
#[test]
#[ignore]
fn live_osv() {
    let root = PathBuf::from(std::env::var("UNSTALE_OSV_LIVE").unwrap());
    let cache = PathBuf::from(std::env::var("UNSTALE_OSV_CACHE").unwrap());
    let st = crate::stack::detect(&root).unwrap();
    let asked = refresh(&cache, &root, &st, &|| false);
    let r = report(&cache, &root).unwrap();
    println!("requests {asked}\n{}", summary(&r));
    for l in lines(&r) {
        println!("{l}");
    }
    println!("--- detail");
    for l in detail_lines(&r) {
        println!("{l}");
    }
}
