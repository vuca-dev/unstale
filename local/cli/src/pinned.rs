//! Tools a repository installs at an exact version outside its manifests: `npm install -g`, `npx`, `pip install`,
//! `uvx`, `cargo install` and the like in CI workflows and Dockerfiles (`npm install -g "@openai/codex@0.180.0"`). No
//! lockfile holds them and no updater of manifests moves them. Merged into the `Stack` by `stack::detect_in`.
//!
//! Only what the file states is read: a command its shell runs, one exact version, and a variable only when it has one
//! literal value where the command runs. Everything else (a range, a tag, an expression, text a script only prints or
//! writes) is left out, never guessed.
//!
//! Nothing says where such a tool comes from: no lockfile records it, and a file has endless ways to set another
//! registry. So none is ever named to anyone (`Dep::public_candidate` is false). The catalog's published list is
//! matched on this machine (`technology`), and a tool the catalog does not list is not asked for.

use regex::Regex;
use semver::Version;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::LazyLock;
use yaml_rust2::parser::{Event, Parser};
use yaml_rust2::{Yaml, YamlLoader};

use crate::stack::Dep;
use crate::usage::Role;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Eco {
    Npm,
    Pypi,
    Cargo,
}

type Pins = Vec<(Eco, String, Version)>;
type Vars = BTreeMap<String, String>;

/// No CI file a person writes is larger (bytes); a generated one is not worth a session start's time.
const LARGEST: u64 = 1 << 20;
/// No variables a person sets, or scripts one file's aliases and defaults repeat, come to more (bytes): past these
/// nothing is read, for each is copied for every step.
const VARS: usize = 32 << 10;
const REPEATED: usize = 8 << 20;
/// What an entry costs beside its text.
const NODE: usize = 64;

/// Whether `path` (relative to the repository root, `/` separators) is a file whose commands are read: a GitHub
/// Actions workflow or action, GitLab CI, or a Dockerfile, that is the project's own (not an example, a fixture or a
/// template).
pub fn reads(path: &str) -> bool {
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    let yaml = name.ends_with(".yml") || name.ends_with(".yaml");
    let file = (yaml && dir == ".github/workflows") || action(name) || name == ".gitlab-ci.yml" || dockerfile(name);
    file && !path.contains("{{") && matches!(crate::usage::path_role(path), Role::App | Role::Tooling)
}

fn action(name: &str) -> bool {
    matches!(name, "action.yml" | "action.yaml")
}

fn dockerfile(name: &str) -> bool {
    /// `Dockerfile.<this>`: an ignore list, prose, a template or a copy, not a Dockerfile.
    const NOT: &[&str] = &["dockerignore", "md", "txt", "j2", "jinja", "jinja2", "tmpl", "tpl", "template", "erb", "in", "example", "sample", "orig", "bak"];
    let name = name.to_ascii_lowercase();
    match name.strip_prefix("dockerfile").or_else(|| name.strip_prefix("containerfile")) {
        Some(rest) => rest.is_empty() || rest.strip_prefix('.').is_some_and(|r| !NOT.contains(&r.rsplit('.').next().unwrap_or(r))),
        None => name.ends_with(".dockerfile"),
    }
}

/// Adds the tools `files` (paths relative to `root`) pin to `deps`. A package some manifest declares keeps the
/// manifest's versions alone, and a package of the repository itself (`own`) is no dependency.
pub fn detect(root: &Path, files: &[String], own: &BTreeSet<String>, deps: &mut BTreeMap<String, Dep>) {
    // PyPI and crates.io read `my_tool` and `My-Tool` as one name.
    let same = |purl: &str| purl.strip_prefix("pkg:cargo/").map_or(purl.to_string(), |n| format!("pkg:cargo/{}", crate::cargo::fold_name(n)));
    let taken: BTreeSet<String> = deps.keys().chain(own).map(|p| same(p)).collect();
    let attr = crate::usage::attr_roles(root);
    let texts: Vec<(&String, String)> = files
        .iter()
        .filter(|f| attr(f).is_none_or(|r| matches!(r, Role::App | Role::Tooling)))
        .filter_map(|f| Some((f, load(root, f)?)))
        .collect();
    // An action's environment reaches the steps after it, whichever file they are in.
    let actions: Vec<&str> = texts.iter().filter(|(f, _)| action(f.rsplit('/').next().unwrap_or(f))).map(|(_, t)| t.as_str()).collect();
    for (file, text) in &texts {
        let dir = file.rsplit_once('/').map_or(".", |(d, _)| d);
        for (eco, name, version) in read(file, text, &actions) {
            let (name, purl) = match eco {
                Eco::Npm => (name.clone(), crate::util::npm_purl(&name)),
                Eco::Pypi => (crate::pypi::normalize(&name), crate::pypi::purl(&name)),
                Eco::Cargo => (name.clone(), crate::util::cargo_purl(&name)),
            };
            if taken.contains(&same(&purl)) {
                continue;
            }
            let d = deps.entry(purl).or_insert_with(|| Dep::new(&name, false));
            d.unaliased = true;
            d.pinned = true;
            d.own_dirs.insert(dir.to_string());
            // Its own install, covered by no lockfile: never ahead of what a manifest installs.
            d.read_under(dir, Some(version), format!("pinned in {file}"), true, None, None);
        }
    }
}

fn load(root: &Path, path: &str) -> Option<String> {
    let path = root.join(path);
    std::fs::metadata(&path).ok().filter(|m| m.len() <= LARGEST)?;
    std::fs::read_to_string(path).ok()
}

/// The catalog's id of the technology released as the package `purl`, as central builds it (`technologyId` in
/// central/src/onboarding/identity.ts): a readable name, then the
/// start of the package URL's digest. Matched against the published list, so nothing is sent to find out.
pub fn technology(name: &str, purl: &str) -> String {
    let slug: String = name.trim_start_matches('@').to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() || ".-".contains(c) { c } else { '-' }).collect();
    format!("{slug}-{}", &crate::util::sha256_hex(purl.as_bytes())[..8])
}

/// What `path` pins, as text: equal while its pins are, whatever else in the file changes
/// (`session::stack_print`). `None` when it pins nothing.
pub fn print(root: &Path, path: &str) -> Option<String> {
    let pins = read(path, &load(root, path)?, &[]);
    (!pins.is_empty()).then(|| format!("{path} {pins:?}"))
}

/// Every exact pin `text` states, in order. `actions` are the repository's own actions, which may set a variable the
/// file sets too.
fn read(path: &str, text: &str, actions: &[&str]) -> Pins {
    // Most workflows install nothing by name: no need to parse those.
    static INSTALLS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b(?:npm|npx|pnpm|yarn|bunx?|corepack|pip3?|pipx|uvx?|cargo)\b").expect("a valid pattern"));
    static EXACT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[@=]\s*[\x22']?v?[\d$]|==|--vers").expect("a valid pattern"));
    if !INSTALLS.is_match(text) || !EXACT.is_match(text) {
        return vec![];
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    if dockerfile(name) {
        docker(text)
    } else {
        // One file that does not parse, or a second document, is nothing to guess from.
        match (if bounded(text) { YamlLoader::load_from_str(text).unwrap_or_default() } else { vec![] }).as_slice() {
            [doc] if name == ".gitlab-ci.yml" => gitlab(doc, text),
            [doc] => github(doc, text, actions),
            _ => vec![],
        }
    }
}

/// Whether a YAML text is one a CI could mean: not nested past any real file (the loader recurses), nor one whose
/// aliases expand to a document of another size (the loader copies what each names).
fn bounded(text: &str) -> bool {
    const DEEP: usize = 200;
    let mut open = vec![(0, 0usize)];
    let mut named: BTreeMap<usize, usize> = BTreeMap::new();
    let mut parser = Parser::new_from_str(text);
    while let Ok((event, _)) = parser.next_token() {
        let (anchor, size) = match event {
            Event::StreamEnd => return open[0].1 < REPEATED,
            Event::Scalar(v, _, a, _) => (a, NODE + v.len()),
            Event::Alias(a) => (0, named.get(&a).copied().unwrap_or(NODE)),
            Event::SequenceStart(a, _) | Event::MappingStart(a, _) if open.len() < DEEP => {
                open.push((a, NODE));
                continue;
            }
            Event::SequenceStart(..) | Event::MappingStart(..) => return false,
            Event::SequenceEnd | Event::MappingEnd => open.pop().expect("opened"),
            _ => continue,
        };
        named.insert(anchor, size);
        let sum = &mut open.last_mut().expect("never empty").1;
        *sum = sum.saturating_add(size);
    }
    false
}

fn scalar(y: &Yaml) -> Option<String> {
    match y {
        Yaml::String(s) | Yaml::Real(s) => Some(s.clone()),
        Yaml::Integer(i) => Some(i.to_string()),
        _ => None,
    }
}

/// `under` with a mapping's literal variables over it; one whose value is not a plain literal is unknown.
fn with_vars(under: &Vars, map: &Yaml) -> Vars {
    let mut out = under.clone();
    for (k, v) in map.as_hash().into_iter().flatten() {
        let Some(k) = k.as_str() else { continue };
        match scalar(v).or_else(|| scalar(&v["value"])).filter(|v| literal(v)) {
            Some(v) => out.insert(k.to_string(), v),
            None => out.remove(k),
        };
    }
    if many(&out) { Vars::new() } else { out }
}

fn many(vars: &Vars) -> bool {
    vars.iter().map(|(k, v)| NODE + k.len() + v.len()).sum::<usize>() > VARS
}

fn literal(v: &str) -> bool {
    !v.is_empty() && !v.contains(|c: char| c.is_whitespace() || "$`%'\"\\".contains(c) || c.is_control())
}

/// A workflow's or a composite action's `run` steps, and the `command` a step hands an action that runs one (a retry).
fn github(doc: &Yaml, text: &str, actions: &[&str]) -> Pins {
    let mut out = vec![];
    let mut settled = Settled { texts: std::iter::once(text).chain(actions.iter().copied()).collect(), known: BTreeMap::new() };
    let top = with_vars(&Vars::new(), &doc["env"]);
    let mut steps = |list: &Yaml, vars: &Vars, shell: Option<&str>| {
        for step in list.as_vec().into_iter().flatten().filter(|s| !never(s)) {
            let mut vars = with_vars(vars, &step["env"]);
            if let Some(run) = step["run"].as_str() {
                if step["shell"].as_str().or(shell).is_none_or(posix) {
                    vars.retain(|k, v| run.contains(k.as_str()) && settled.of(k, v));
                    out.extend(script(&expressions(run, &vars), &mut vars));
                }
            } else if let Some(run) = step["with"]["command"].as_str().filter(|_| step["uses"].as_str().is_some_and(|u| u.contains("retry"))) {
                vars.retain(|k, v| run.contains(k.as_str()) && settled.of(k, v));
                out.extend(script(&expressions(run, &vars), &mut vars));
            }
        }
    };
    let shell = |y: &Yaml| y["defaults"]["run"]["shell"].as_str().map(str::to_string);
    for (_, job) in doc["jobs"].as_hash().into_iter().flatten().filter(|(_, j)| !never(j)) {
        steps(&job["steps"], &with_vars(&top, &job["env"]), shell(job).or_else(|| shell(doc)).as_deref());
    }
    steps(&doc["runs"]["steps"], &Vars::new(), None);
    out
}

/// A step or job switched off (`if: false`).
fn never(y: &Yaml) -> bool {
    y["if"].as_bool() == Some(false) || y["if"].as_str().is_some_and(|c| c.trim().trim_start_matches("${{").trim_end_matches("}}").trim() == "false")
}

/// Whether a step's `shell` reads its script as a shell does (`python` and custom interpreters do not).
fn posix(shell: &str) -> bool {
    let program = shell.split_whitespace().next().unwrap_or("");
    matches!(program.rsplit('/').next().unwrap_or(program), "bash" | "sh" | "zsh" | "dash" | "pwsh" | "powershell")
}

/// Every job's scripts. `before_script` and `script` run in one shell; `after_script` in its own.
fn gitlab(doc: &Yaml, text: &str) -> Pins {
    let mut out = vec![];
    let mut settled = Settled { texts: vec![text], known: BTreeMap::new() };
    let top = with_vars(&Vars::new(), &doc["variables"]);
    let first = |a: &Yaml, b: &Yaml, c: &Yaml| [a, b, c].into_iter().find(|y| !y.is_badvalue()).cloned().unwrap_or(Yaml::BadValue);
    if unscheduled(&doc["workflow"]) {
        return out;
    }
    let mut size = 0;
    for (name, job) in doc.as_hash().into_iter().flatten() {
        if job.as_hash().is_none() || unscheduled(job) || matches!(name.as_str(), Some("variables" | "default" | "workflow" | "include")) {
            continue;
        }
        let mut vars = with_vars(&top, &job["variables"]);
        vars.retain(|k, v| settled.of(k, v));
        let mut lines = vec![];
        // A template (`extends`) may hold the one and not the other.
        let inherited = |y: &Yaml| if job["script"].is_badvalue() { Yaml::BadValue } else { y.clone() };
        items(&first(&job["before_script"], &inherited(&doc["default"]["before_script"]), &inherited(&doc["before_script"])), &mut lines);
        items(&job["script"], &mut lines);
        size += lines.iter().map(|l| NODE + l.len()).sum::<usize>();
        if size > REPEATED {
            return vec![];
        }
        out.extend(script(&lines.join("\n"), &mut vars.clone()));
        let mut lines = vec![];
        items(&job["after_script"], &mut lines);
        out.extend(script(&lines.join("\n"), &mut vars));
    }
    out
}

/// A GitLab job or pipeline whose first rule, with no condition, is `when: never`.
fn unscheduled(y: &Yaml) -> bool {
    let rule = &y["rules"][0];
    rule["when"].as_str() == Some("never") && rule.as_hash().is_some_and(|r| r.len() == 1)
}

fn items(y: &Yaml, out: &mut Vec<String>) {
    match y {
        Yaml::Array(a) => a.iter().for_each(|y| items(y, out)),
        y => out.extend(y.as_str().map(str::to_string)),
    }
}

/// `settled`, asked once per variable and value of a file: a workflow's hundred steps share its variables.
struct Settled<'t> {
    texts: Vec<&'t str>,
    known: BTreeMap<(String, String), bool>,
}

impl Settled<'_> {
    fn of(&mut self, name: &str, value: &str) -> bool {
        // Each asks the whole text: past any real number of variables, none is known.
        if self.known.len() > 200 {
            return false;
        }
        *self.known.entry((name.to_string(), value.to_string())).or_insert_with(|| self.texts.iter().all(|t| settled(name, value, t)))
    }
}

/// Whether nothing else in the file may give the variable another value: a step writing it to `$GITHUB_ENV`, a second
/// assignment, `read V`, `for V in …`.
fn settled(name: &str, value: &str, text: &str) -> bool {
    static OTHER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:^|[^\w-])(?:read|for|select|unset|mapfile|readarray|getopts|printf\s+-v)\b([^\n;|&]*)").expect("a valid pattern"));
    static NAMED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?:^|[\s"'])[A-Za-z_]\w*="#).expect("a valid pattern"));
    if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return false;
    }
    let word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
    let mentions = |hay: &str| -> Vec<usize> { hay.match_indices(name).map(|(i, _)| i).filter(|&i| !word(hay[..i].chars().next_back()) && !word(hay[i + name.len()..].chars().next())).collect() };
    for l in text.lines().map(str::trim).filter(|l| !l.starts_with('#')) {
        // A whole file, a tool's output or a built name written there may set anything.
        if (l.contains("GITHUB_ENV") && !NAMED.is_match(l)) || (l.contains("exportVariable") && !mentions(l).is_empty()) {
            return false;
        }
        for i in mentions(l) {
            if l[..i].ends_with(['$', '.', '-']) || l[..i].ends_with("${") {
                continue;
            }
            let rest = &l[i + name.len()..];
            let given = match rest.trim_start_matches(['"', '\'']).trim_start().strip_prefix([':', '=']) {
                Some(v) => v.trim_start().trim_start_matches(['"', '\'']),
                None if rest.starts_with("<<") || rest.starts_with("+=") => return false,
                None => continue,
            };
            // The same value again changes nothing; anything longer or other does.
            if !given.strip_prefix(value).is_some_and(|r| !r.starts_with(|c: char| c.is_ascii_alphanumeric() || ".-_+$".contains(c))) {
                return false;
            }
        }
        if OTHER.captures_iter(l).any(|c| mentions(&c[1]).iter().any(|&i| !c[1][..i].ends_with(['$', '{']))) {
            return false;
        }
    }
    true
}

/// `${{ env.X }}` replaced by its value; any other expression is unknown (`UNKNOWN`).
fn expressions(text: &str, vars: &Vars) -> String {
    static EXPR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)\$\{\{(.*?)\}\}").expect("a valid pattern"));
    // Past the last close none ends: each open one would be looked for to the end of the text.
    let (text, rest) = text.split_at(text.rfind("}}").map_or(0, |i| i + 2));
    EXPR.replace_all(text, |c: &regex::Captures| c[1].trim().strip_prefix("env.").and_then(|k| vars.get(k)).cloned().unwrap_or(UNKNOWN.to_string())).into_owned() + rest
}

/// Stands for a value the file does not state: no version, name or registry holding it is read.
const UNKNOWN: char = '\u{1}';
/// Encloses the name of a variable in a word until its command runs.
const VAR: char = '\u{2}';

/// Each stage's `RUN` commands, with its `ARG` and `ENV` as Docker scopes them: an `ARG` before the first `FROM` holds
/// in a stage only where the stage declares it again, and a stage built on another keeps that stage's `ENV`.
fn docker(text: &str) -> Pins {
    let mut out = vec![];
    let (mut global, mut args, mut env) = (Vars::new(), Vars::new(), Vars::new());
    let mut stages: BTreeMap<String, Vars> = BTreeMap::new();
    let mut stage: Option<String> = None;
    let mut started = false;
    let mut lines = text.lines();
    while let Some(first) = lines.next() {
        if first.trim_start().starts_with('#') {
            continue;
        }
        // Docker drops comment and empty lines inside a continued instruction.
        let mut line = first.trim().to_string();
        while line.ends_with('\\') {
            line.pop();
            line.truncate(line.trim_end().len());
            let Some(next) = lines.by_ref().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#')) else { break };
            line.push(' ');
            line.push_str(next);
        }
        let (op, rest) = line.split_once(char::is_whitespace).unwrap_or((&line, ""));
        let (op, mut rest) = (op.to_ascii_uppercase(), rest.trim());
        let mut body = String::new();
        if matches!(op.as_str(), "RUN" | "COPY" | "ADD") {
            for (end, dash) in heredocs(rest) {
                for l in lines.by_ref() {
                    if (if dash { l.trim_start_matches('\t') } else { l }) == end {
                        break;
                    }
                    body += l;
                    body.push('\n');
                }
            }
        }
        if many(&global) || many(&args) || many(&env) || stages.len() > 200 {
            return vec![];
        }
        let used = |t: &str| -> Vars { args.iter().chain(&env).filter(|(k, _)| t.contains(k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect() };
        match op.as_str() {
            "FROM" => {
                if let Some(s) = stage.take() {
                    stages.insert(s, std::mem::take(&mut env));
                }
                started = true;
                let words: Vec<&str> = rest.split_whitespace().filter(|w| !w.starts_with("--")).collect();
                env = words.first().and_then(|b| stages.get(&b.to_ascii_lowercase())).cloned().unwrap_or_default();
                args = Vars::new();
                stage = words.get(2).map(|s| s.to_ascii_lowercase());
            }
            "ARG" | "ENV" => {
                let vars = used(rest);
                let spaced = rest.split_once(char::is_whitespace).filter(|(k, _)| op == "ENV" && !k.contains('='));
                let set: Vec<(String, Option<String>)> = match spaced {
                    Some((k, v)) => vec![(k.to_string(), Some(v.trim().to_string()))],
                    None => lex(rest).into_iter().flat_map(|c| c.words).map(|w| w.split_once('=').map_or((w.clone(), None), |(k, v)| (k.to_string(), Some(fill(v, &vars))))).collect(),
                };
                for (k, v) in set {
                    let v = v.or_else(|| global.get(&k).cloned()).filter(|v| literal(v));
                    let to = if op == "ENV" { &mut env } else if started { &mut args } else { &mut global };
                    match v {
                        Some(v) => to.insert(k, v),
                        None => to.remove(&k),
                    };
                }
            }
            "RUN" => {
                // `RUN --mount=type=cache,… npm install …`
                while let Some(r) = rest.strip_prefix("--").and_then(|r| r.split_once(char::is_whitespace)) {
                    rest = r.1.trim_start();
                }
                let mut vars = used(&format!("{rest}\n{body}"));
                if rest.starts_with("<<") {
                    if body.lines().next().is_none_or(|l| l.strip_prefix("#!").is_none_or(|l| l.split(['/', ' ']).any(posix))) {
                        out.extend(script(&body, &mut vars));
                    }
                } else if let Ok(words) = serde_json::from_str::<Vec<String>>(rest) {
                    out.extend(pins(&words, 0));
                } else {
                    out.extend(script(&format!("{rest}\n{body}"), &mut vars));
                }
            }
            _ => {}
        }
    }
    out
}

/// The heredocs a line opens: the word that ends each, and whether leading tabs are dropped (`<<-`).
fn heredocs(line: &str) -> Vec<(String, bool)> {
    static OPEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?:^|[^<])<<(-?)\s*["'\\]?([A-Za-z_][\w.-]*)"#).expect("a valid pattern"));
    OPEN.captures_iter(line).map(|c| (c[2].to_string(), !c[1].is_empty())).collect()
}

/// One simple command as the shell reads it.
#[derive(Debug, Default)]
struct Cmd {
    /// Quotes removed; a variable stands as `VAR name VAR` (`fill`).
    words: Vec<String>,
    /// Not in a subshell and not after `||`: an assignment here is the script's own.
    always: bool,
    /// After `&&`: what it assigns is sure only for the rest of that chain.
    and: bool,
}

/// Runs down a script: assignments outside branches and loops set `vars` for what follows, and every install command
/// gives its pins.
fn script(text: &str, vars: &mut Vars) -> Pins {
    let mut out = vec![];
    let mut depth = 0usize;
    let mut chained: Vec<String> = vec![];
    for c in lex(text) {
        if !c.and {
            for k in chained.drain(..) {
                vars.remove(&k);
            }
        }
        let first = c.words.first().map(String::as_str).unwrap_or("");
        match first {
            "if" | "for" | "while" | "until" | "case" | "select" | "{" => depth += 1,
            "fi" | "done" | "esac" | "}" => depth = depth.saturating_sub(1),
            _ => {}
        }
        // A name a loop, `read` or a branch may set is unknown from there on.
        if matches!(first, "for" | "select" | "read" | "unset" | "mapfile" | "readarray" | "getopts") || c.words.iter().any(|w| w == "read") {
            c.words.iter().for_each(|w| drop(vars.remove(w)));
        }
        // What another file or a built string sets is not stated here.
        let runs = program(&c.words).first().map(String::as_str).unwrap_or("");
        if matches!(runs, "source" | "." | "eval" | "builtin") || (first == "export" && c.words.iter().any(|w| w.starts_with(UNKNOWN))) {
            vars.clear();
        }
        let skip = usize::from(matches!(first, "export" | "readonly" | "local" | "declare" | "typeset"));
        let assigned: Vec<Option<(&str, &str)>> = c.words[skip..].iter().map(|w| w.split_once('=').filter(|(k, _)| variable_name(k))).collect();
        if !assigned.is_empty() && assigned.iter().all(Option::is_some) {
            for (k, v) in assigned.into_iter().flatten() {
                if c.and {
                    chained.push(k.to_string());
                }
                match Some(fill(v, vars)).filter(|v| literal(v) && c.always && depth == 0) {
                    Some(v) => vars.insert(k.to_string(), v),
                    None => vars.remove(k),
                };
            }
            continue;
        }
        // `then V=…`, `declare -r V=…`, `V=… command`: set in a way not followed here.
        for w in &c.words {
            if let Some((k, _)) = w.split_once('=') {
                vars.remove(k);
            }
        }
        let words: Vec<String> = c.words.iter().map(|w| fill(w, vars)).collect();
        out.extend(pins(&words, 0));
    }
    out
}

/// A word with its variables' values; one without a known value is `UNKNOWN`.
fn fill(word: &str, vars: &Vars) -> String {
    word.split(VAR).enumerate().map(|(i, p)| if i % 2 == 0 { p.to_string() } else { vars.get(p).cloned().unwrap_or(UNKNOWN.to_string()) }).collect()
}

/// The simple commands of a script: split at newlines and shell operators outside quotes, comments and heredoc bodies
/// dropped. A quote that never closes ends the reading there, without its command.
fn lex(text: &str) -> Vec<Cmd> {
    let mut out: Vec<Cmd> = vec![Cmd { words: vec![], always: true, and: false }];
    let mut word: Option<String> = None;
    let mut quote: Option<char> = None;
    let mut parens = 0usize;
    let mut docs: Vec<(String, bool)> = vec![];
    let last = text.rfind('}').unwrap_or(0);
    let mut at = 0;
    while let Some(c) = text[at..].chars().next() {
        let rest = &text[at..];
        at += c.len_utf8();
        if c == '$' && quote != Some('\'') {
            // `$X` and `${X}`; `$(…)` is a command; any other form (`${X:-1}`, `$1`) is unknown.
            let (var, n) = match rest[1..].strip_prefix('{') {
                Some(_) if at > last => (None, 0),
                Some(r) => r.split_once('}').map_or((None, 0), |(k, _)| (Some(k), k.len() + 2)),
                None => {
                    let n = rest[1..].bytes().take_while(|b| b.is_ascii_alphanumeric() || *b == b'_').count();
                    (Some(&rest[1..1 + n]), n)
                }
            };
            let w = word.get_or_insert_default();
            match var.filter(|v| variable_name(v)) {
                Some(v) => w.extend([VAR].into_iter().chain(v.chars()).chain([VAR])),
                None => w.push(UNKNOWN),
            }
            at += n;
            continue;
        }
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"') | None, '\\') => {
                let n = text[at..].chars().next();
                at += n.map_or(0, char::len_utf8);
                if let Some(n) = n.filter(|n| *n != '\n') {
                    word.get_or_insert_default().push(n);
                }
            }
            (Some(_), c) => word.get_or_insert_default().push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None, '#') if word.is_none() => at += text[at..].find('\n').unwrap_or(text.len() - at),
            // PowerShell's block comment.
            (None, '<') if rest.starts_with("<#") => at += text[at..].find("#>").map_or(text.len() - at, |n| n + 2),
            // `list=(a b c)`: words, not a command.
            (None, '(') if word.as_ref().is_some_and(|w| w.ends_with('=')) => {
                at += text[at..].find(')').map_or(text.len() - at, |n| n + 1);
                word.get_or_insert_default().push(UNKNOWN);
            }
            (None, c) if c.is_whitespace() || ";|&()`".contains(c) => {
                let cmd = out.last_mut().expect("never empty");
                cmd.words.extend(word.take());
                if c != '\n' && c.is_whitespace() {
                    continue;
                }
                match c {
                    '(' | '`' => parens += 1,
                    ')' => parens = parens.saturating_sub(1),
                    _ => {}
                }
                let or = c == '|';
                if cmd.words.is_empty() {
                    cmd.always = (cmd.always && !or) && parens == 0;
                } else {
                    out.push(Cmd { words: vec![], always: !or && parens == 0, and: c == '&' });
                }
                if c == '\n' {
                    for (end, dash) in docs.drain(..) {
                        while at < text.len() {
                            let l = text[at..].split('\n').next().unwrap_or("");
                            at = (at + l.len() + 1).min(text.len());
                            if (if dash { l.trim_start_matches('\t') } else { l }) == end {
                                break;
                            }
                        }
                    }
                }
            }
            (None, '<') if rest.starts_with("<<") => {
                static HERE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"^<<(-?)[ \t]*["'\\]?([A-Za-z_][\w.-]*)"#).expect("a valid pattern"));
                docs.extend(HERE.captures(rest).map(|c| (c[2].to_string(), !c[1].is_empty())));
                at += 1;
                word.get_or_insert_default().push_str("<<");
            }
            (None, c) => word.get_or_insert_default().push(c),
        }
    }
    let last = out.last_mut().expect("never empty");
    if quote.is_some() {
        last.words.clear();
    } else {
        last.words.extend(word);
    }
    out.retain(|c| !c.words.is_empty());
    out
}

fn variable_name(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// The command's words from its program on: past `sudo`, `KEY=value` prefixes, shell keywords and `timeout 60`.
fn program(cmd: &[String]) -> &[String] {
    let mut c = cmd;
    while let Some(w) = c.first() {
        match w.as_str() {
            "sudo" | "timeout" => {
                let limit = w == "timeout";
                c = &c[1..];
                while c.first().is_some_and(|w| w.starts_with('-')) {
                    c = &c[1..];
                }
                if limit && !c.is_empty() {
                    c = &c[1..];
                }
            }
            "env" | "exec" | "time" | "command" | "if" | "then" | "else" | "do" | "!" | "{" => c = &c[1..],
            w if w.split_once('=').is_some_and(|(k, _)| variable_name(k)) => c = &c[1..],
            _ => break,
        }
    }
    c
}

/// How a command names packages: every argument, only what it runs (`npx pkg@1.2.3 args…`), or only its `--with`
/// options (`uv run --with pkg==1.2.3 script.py`).
#[derive(Clone, Copy, PartialEq)]
enum Takes {
    All,
    First,
    With,
}

fn pins(cmd: &[String], nested: u8) -> Pins {
    let mut w: Vec<&str> = program(cmd).iter().map(String::as_str).collect();
    // `/opt/venv/bin/pip`, `./uv`, `python3.14`: the program by its own name.
    if let Some(first) = w.first_mut() {
        *first = first.rsplit('/').next().unwrap_or(first);
        if first.strip_prefix("python").is_some_and(|v| v.bytes().all(|b| b.is_ascii_digit() || b == b'.')) {
            *first = "python";
        }
    }
    // `bash -lc "npm install …"`: the script it is given.
    if let ["bash" | "sh" | "zsh", flag, inner, ..] = w.as_slice()
        && flag.starts_with('-')
        && flag.ends_with('c')
        && nested < 3
    {
        return lex(inner).iter().flat_map(|c| pins(&c.words.iter().map(|w| fill(w, &Vars::new())).collect::<Vec<_>>(), nested + 1)).collect();
    }
    if let ["corepack", "npm" | "pnpm" | "yarn", ..] = w.as_slice() {
        w.remove(0);
    }
    let (eco, takes, args) = match w.as_slice() {
        ["npm", "install" | "i" | "add", a @ ..] | ["pnpm", "add" | "install" | "i", a @ ..] | ["bun", "add" | "install" | "i", a @ ..] | ["yarn", "global", "add", a @ ..] | ["yarn", "add", a @ ..] | ["corepack", "prepare" | "install" | "use", a @ ..] => (Eco::Npm, Takes::All, a),
        ["npx" | "bunx", a @ ..] | ["npm", "exec" | "x", a @ ..] | ["pnpm" | "yarn", "dlx", a @ ..] | ["bun", "x", a @ ..] => (Eco::Npm, Takes::First, a),
        ["pip" | "pip3", "install", a @ ..] | ["python", "-m", "pip", "install", a @ ..] | ["uv", "pip", "install", a @ ..] | ["uv", "tool", "install", a @ ..] | ["pipx", "install", a @ ..] => (Eco::Pypi, Takes::All, a),
        ["uvx", a @ ..] | ["uv", "tool", "run", a @ ..] | ["pipx", "run", a @ ..] => (Eco::Pypi, Takes::First, a),
        ["uv", "run", a @ ..] => (Eco::Pypi, Takes::With, a),
        ["cargo", t, "install" | "binstall", a @ ..] if t.starts_with('+') => (Eco::Cargo, Takes::All, a),
        ["cargo", "install" | "binstall", a @ ..] => (Eco::Cargo, Takes::All, a),
        _ => return vec![],
    };
    let mut named: Vec<&str> = vec![];
    let mut version: Option<&str> = None;
    let mut ran = false;
    let mut it = args.iter().copied();
    while let Some(a) = it.next() {
        if a.starts_with('-') {
            let (flag, value) = a.split_once('=').map_or((a, None), |(f, v)| (f, Some(v)));
            match (eco, flag) {
                // Nothing is installed, or not the registry's package.
                (_, "--dry-run" | "--list" | "--git" | "--path") => return vec![],
                (Eco::Cargo, "-n") => return vec![],
                (Eco::Cargo, "--version" | "--vers") => version = value.or_else(|| it.next()),
                // The packages a runner installs, when they are not the command it runs.
                (Eco::Npm, "--package" | "-p") | (Eco::Pypi, "--from" | "--with" | "--spec") if takes != Takes::All => {
                    ran |= flag != "--with";
                    named.extend(value.or_else(|| it.next()));
                }
                (Eco::Cargo, "--features" | "-F" | "--root" | "--target" | "--target-dir" | "--profile" | "--bin" | "--example" | "--jobs" | "-j") if value.is_none() => {
                    it.next();
                }
                _ => {}
            }
            continue;
        }
        if takes == Takes::All {
            named.push(a);
        } else {
            if !ran && takes == Takes::First {
                named.push(a);
            }
            break;
        }
    }
    if let (Eco::Cargo, Some(v), [name]) = (eco, version, named.as_slice()) {
        return pin(eco, name, v.trim_start_matches('=')).into_iter().collect();
    }
    named
        .into_iter()
        .filter_map(|a| {
            let (name, v) = match eco {
                Eco::Pypi => a.split_once("==").or_else(|| a.split_once('@'))?,
                _ => a.rsplit_once('@')?,
            };
            pin(eco, name, v)
        })
        .collect()
}

/// A package at one exact version, or nothing: a range, a tag, a local build (`+cpu`) or a URL is none.
fn pin(eco: Eco, name: &str, version: &str) -> Option<(Eco, String, Version)> {
    let name = if eco == Eco::Pypi { name.split_once('[').map_or(name, |(n, _)| n) } else { name }.trim();
    let part = |s: &str| s.starts_with(|c: char| c.is_ascii_alphanumeric()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
    let named = match (eco, name.strip_prefix('@')) {
        (Eco::Npm, Some(scoped)) => scoped.split_once('/').is_some_and(|(s, n)| part(s) && part(n)),
        (_, Some(_)) => false,
        _ => part(name),
    };
    if !named || version.contains('+') {
        return None;
    }
    let v = match eco {
        Eco::Pypi => crate::pypi::parse_version(version.trim()).filter(|_| !version.contains('*')),
        _ => Version::parse(version.trim().trim_start_matches('v')).ok(),
    }?;
    Some((eco, name.to_string(), v))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(path: &str, text: &str) -> Vec<String> {
        read(path, text, &[]).into_iter().map(|(e, n, v)| format!("{e:?} {n} {v}")).collect()
    }
    fn run(cmd: &str) -> Vec<String> {
        let body: String = cmd.lines().map(|l| format!("          {l}\n")).collect();
        at(".github/workflows/ci.yml", &format!("jobs:\n  a:\n    steps:\n      - run: |\n{body}"))
    }

    #[test]
    fn a_workflow_pin_through_a_variable_is_read() {
        let wf = "env:\n  CLAUDE_CODE_VERSION: 2.1.296 # bump with care\njobs:\n  a:\n    steps:\n      - name: Install\n        run: |\n          set -e\n          npm install -g \"@anthropic-ai/claude-code@$CLAUDE_CODE_VERSION\" --no-audit --no-fund >/dev/null\n";
        assert_eq!(at(".github/workflows/agents.yml", wf), ["Npm @anthropic-ai/claude-code 2.1.296"]);
        assert_eq!(at(".github/workflows/a.yml", &wf.replace("$CLAUDE_CODE_VERSION", "${{ env.CLAUDE_CODE_VERSION }}")), ["Npm @anthropic-ai/claude-code 2.1.296"]);
        assert!(at(".github/workflows/a.yml", &wf.replace("jobs:", "  X: 1\njobs:\n  b:\n    env:\n      CLAUDE_CODE_VERSION: 2.1.300")).is_empty(), "two values: neither is the version");
    }

    #[test]
    fn each_installer_names_its_packages() {
        assert_eq!(run("npx -y prettier@3.8.1 --check foo@9.9.9"), ["Npm prettier 3.8.1"]);
        assert_eq!(run("npm exec --package=turbo@2.11.10 -- turbo run x@1.0.0"), ["Npm turbo 2.11.10"]);
        assert_eq!(run("sudo corepack enable && corepack prepare pnpm@9.15.4 --activate"), ["Npm pnpm 9.15.4"]);
        assert_eq!(run("/opt/v/bin/pip install 'uvicorn[standard]==0.30.1' requests"), ["Pypi uvicorn 0.30.1"]);
        assert_eq!(run("python3.14 -m pip install ruff==0.15.0"), ["Pypi ruff 0.15.0"]);
        assert_eq!(run("uvx --from mypy==1.15.0 mypy src"), ["Pypi mypy 1.15.0"]);
        assert_eq!(run("uv run --with packaging==26.2 python x.py"), ["Pypi packaging 26.2.0"]);
        assert_eq!(run("pipx run --spec 'bandit[sarif]==1.9.4' bandit -f sarif -i x"), ["Pypi bandit 1.9.4"], "the tool's own -f and -i are not pip's");
        assert_eq!(run("cargo install --locked cargo-deny --version 0.20.2"), ["Cargo cargo-deny 0.20.2"]);
        assert_eq!(run("cargo binstall cargo-nextest@0.9.133 cargo-audit@0.22.2 -y"), ["Cargo cargo-nextest 0.9.133", "Cargo cargo-audit 0.22.2"]);
    }

    #[test]
    fn what_is_not_one_exact_version_is_left_out() {
        for c in [
            "npm install -g typescript@latest", "npm i -g npm@11", "npm i -g foo@^1.2.3", "npm i foo@$UNKNOWN", "npm i foo@${{ inputs.v }}", "npm ci",
            "cargo install hyperfine --version 1.20", "cargo install --git https://github.com/a/b x@1.0.0", "cargo test -p zip@0.6.6",
            "pip install git+https://github.com/a/b.git@1.2.0", "pip install torch==2.15.0+cpu", "pip install foo==1.*", "pip install foo>=1.2.3",
            "echo \"npm install -g foo@1.2.3\"", "docker run node npm i foo@1.2.3", "true # npm i foo@1.2.3",
        ] {
            assert!(run(c).is_empty(), "{c}: {:?}", run(c));
        }
    }

    #[test]
    fn prose_and_other_keys_are_not_commands() {
        let wf = "name: x\ninputs:\n  v:\n    description: |\n      npm install -g foo@1.2.3\n    default: npx bar@1.0.0\njob:\n  script:\n    - pip install twine==6.2.0\n    - npm run build\n  other:\n    - pip install nope==1.0.0\n";
        assert_eq!(at(".gitlab-ci.yml", wf), ["Pypi twine 6.2.0"]);
        let ruled = |rule: &str| at(".gitlab-ci.yml", &format!("job:\n  rules: [{rule}]\n  script: [pip install twine==6.2.0]\n"));
        assert!(ruled("{when: never}").is_empty());
        assert_eq!(ruled("{if: $X, when: never}, {when: always}").len(), 1);
    }

    #[test]
    fn a_dockerfile_run_is_read_across_lines_and_arguments() {
        let d = "FROM node:24\nARG CODEX_VERSION=0.180.0\nCOPY a@1.0.0 b\n# RUN npm i -g old@1.0.0\nRUN --mount=type=cache,target=/root/.npm apt-get update \\\n  # the agent\n  && npm install -g \\\n    @openai/codex@${CODEX_VERSION} \\\n    npm@12.0.2\n";
        assert_eq!(at("docker/Dockerfile.ci", d), ["Npm @openai/codex 0.180.0", "Npm npm 12.0.2"]);
    }

    #[test]
    fn only_the_projects_own_workflows_and_dockerfiles_are_read() {
        for p in [".github/workflows/ci.yml", ".github/actions/setup/action.yml", "action.yml", ".gitlab-ci.yml", "Dockerfile", "docker/web.Dockerfile", ".devcontainer/Dockerfile"] {
            assert!(reads(p), "{p}");
        }
        for p in ["examples/app/Dockerfile", "tests/fixtures/Dockerfile", ".github/dependabot.yml", "catalog/tool.yaml", "scripts/x.sh", "vendor/a/Dockerfile", "Dockerfile.dockerignore", "Dockerfile.md", "{{cookiecutter.slug}}/Dockerfile"] {
            assert!(!reads(p), "{p}");
        }
    }

    #[test]
    fn a_pin_joins_the_stack_beside_what_manifests_declare() {
        let d = tempfile::tempdir().unwrap();
        let w = |p: &str, t: &str| {
            let p = d.path().join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, t).unwrap();
        };
        w("package.json", r#"{"name":"mine","version":"1.0.0","private":true,"devDependencies":{"prettier":"3.9.0"}}"#);
        w(".github/workflows/a.yml", "jobs:\n  a:\n    steps:\n      - run: npx prettier@3.8.1 .\n      - run: npm i -g mine@0.9.0 @openai/codex@0.180.0\n");
        w(".github/workflows/b.yml", "jobs:\n  a:\n    steps:\n      - run: npm i -g @openai/codex@0.170.0\n");
        let st = crate::stack::detect_in(d.path(), &crate::privacy::Env::default()).unwrap();
        let p = &st.deps["pkg:npm/prettier"];
        assert!(!p.pinned && p.readings.len() == 1 && p.version == Version::parse("3.9.0").ok(), "the manifest's version stands");
        assert!(!st.deps.contains_key("pkg:npm/mine"), "the repository's own package");
        let c = &st.deps[&crate::util::npm_purl("@openai/codex")];
        assert!(c.pinned && !c.public_candidate);
        assert_eq!((c.version.clone(), c.source.as_str()), (Version::parse("0.170.0").ok(), "pinned in .github/workflows/b.yml"), "the oldest pin of a directory");
    }

    #[test]
    fn a_variable_is_read_only_where_it_has_one_value() {
        let env = |script: &str| {
            let body: String = script.lines().map(|l| format!("          {l}\n")).collect();
            at(".github/workflows/ci.yml", &format!("env:\n  V: 3.8.1\njobs:\n  a:\n    steps:\n      - run: |\n{body}"))
        };
        for ok in ["npm i -g prettier@$V", "npm i -g \"prettier@${V}\"", "if true; then npm i -g prettier@$V; fi"] {
            assert_eq!(env(ok), ["Npm prettier 3.8.1"], "{ok}");
        }
        for no in [
            "echo \"V=9.9.9\" >> $GITHUB_ENV\nnpm i -g prettier@$V",
            "read V < version.txt\nnpm i -g prettier@$V",
            "for V in 1.0.0 2.0.0; do npm i -g prettier@$V; done",
            "npm i -g 'prettier@$V'",
            "npm i -g prettier@${V:-3.0.0}",
        ] {
            assert!(env(no).is_empty(), "{no}: {:?}", env(no));
        }
        assert_eq!(run("V=3.8.1\nnpm i -g prettier@$V"), ["Npm prettier 3.8.1"]);
        for no in [
            "V=3.8.1\nif x; then V=3.0.0; fi\nnpm i -g prettier@$V",
            "V=3.8.1\nif x\nthen\n  V=3.0.0\nfi\nnpm i -g prettier@$V",
            "V=3.8.1\n[ -n \"$X\" ] && V=3.0.0\nnpm i -g prettier@$V",
            "V=3.8.1\nx || V=3.0.0\nnpm i -g prettier@$V",
            "(V=3.8.1)\nnpm i -g prettier@$V",
            "V=$(cat version)\nnpm i -g prettier@$V",
        ] {
            assert!(run(no).is_empty(), "{no}: {:?}", run(no));
        }
        // Another job's variable, and another action's input.
        assert!(at(".github/workflows/a.yml", "jobs:\n  a:\n    env: {V: 3.8.1}\n    steps: [{run: x}]\n  b:\n    steps: [{run: npm i -g prettier@$V}]\n").is_empty());
        assert!(at(".github/workflows/a.yml", "jobs:\n  a:\n    steps:\n      - uses: some/tool@v1\n        with: {version: 1.5.0}\n      - run: npm i -g prettier@$version\n").is_empty());
    }

    #[test]
    fn text_a_script_prints_or_writes_is_no_command() {
        for no in [
            "cat <<EOF > README\nnpm i -g x@1.0.0\nEOF",
            "cat <<-'EOF' > README\n\tnpm i -g x@1.0.0\n\tEOF",
            "echo \"Install with:\nnpm i -g x@1.0.0\n\"",
            "gh pr comment --body 'Run\nnpm i -g x@1.0.0\n'",
            "npm i -g \"x@1.0.0",
        ] {
            assert!(run(no).is_empty(), "{no}: {:?}", run(no));
        }
        assert_eq!(run("cat <<EOF > README\ntext\nEOF\nnpm i -g x@1.0.0"), ["Npm x 1.0.0"], "after the text");
        assert!(at("a.yml", "jobs:\n  a:\n    steps:\n      - shell: python\n        run: |\n          pip install x==1.0.0\n").is_empty());
        assert!(at("a.yml", "jobs:\n  a:\n    steps:\n      - uses: actions/github-script@v8\n        with:\n          script: |\n            npm i -g x@1.0.0\n").is_empty());
        assert!(at("Dockerfile", "FROM a\nCOPY <<EOF /README\nRUN npm i -g x@1.0.0\nEOF\n").is_empty());
    }

    #[test]
    fn yaml_is_read_as_ci_reads_it() {
        for y in [
            "steps: &s\n  - run: >-\n      npm install -g\n      prettier@3.8.1\n",
            "steps: [{run: npm i -g prettier@3.8.1}]\n",
            "steps:\n  - run: \"npm i -g \\\"prettier@3.8.1\\\"\"\n",
        ] {
            let y: String = y.lines().map(|l| format!("    {l}\n")).collect();
            assert_eq!(at("a.yml", &format!("jobs:\n  a:\n{y}")), ["Npm prettier 3.8.1"], "{y}");
        }
        let laughs: String = std::iter::once("a0: &a0 [x, x, x, x, x, x, x, x, x]\n".to_string()).chain((1..12).map(|i| format!("a{i}: &a{i} [{}]\n", vec![format!("*a{}", i - 1); 9].join(", ")))).collect();
        for broken in [laughs.as_str(), &"[".repeat(500_000), &format!("a: {}x", "- ".repeat(500_000)), "jobs: [", "\u{0}", "", "- a\n- b\n", "jobs:\n  a: 1\n"] {
            assert!(at("a.yml", broken).is_empty());
        }
    }

    #[test]
    fn a_dockerfile_scopes_its_variables_by_stage() {
        let d = |t: &str| at("Dockerfile", t);
        assert!(d("ARG V=3.8.1\nFROM a\nRUN npm i -g prettier@$V\n").is_empty(), "not declared again");
        assert_eq!(d("ARG V=3.8.1\nFROM a\nARG V\nRUN npm i -g prettier@$V\n"), ["Npm prettier 3.8.1"]);
        assert_eq!(d("FROM a AS base\nENV V 3.8.1\nFROM base\nRUN npm i -g prettier@$V\n"), ["Npm prettier 3.8.1"]);
        assert!(d("FROM a\nARG V=3.8.1\nFROM b\nRUN npm i -g prettier@$V\n").is_empty());
        assert_eq!(d("FROM a\nRUN <<EOF\nset -e\nnpm i -g prettier@3.8.1\nEOF\nRUN [\"bash\", \"-c\", \"npx turbo@2.0.0\"]\n"), ["Npm prettier 3.8.1", "Npm turbo 2.0.0"]);
    }

    fn stack(files: &[(&str, &str)]) -> crate::stack::Stack {
        let d = tempfile::tempdir().unwrap();
        for (p, t) in files {
            let p = d.path().join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, t).unwrap();
        }
        crate::stack::detect_in(d.path(), &crate::privacy::Env::default()).unwrap()
    }

    #[test]
    fn a_pinned_tool_is_never_named_and_is_matched_by_the_catalogs_own_id() {
        // The ids the live catalog publishes for these packages.
        for (name, purl, id) in [
            ("prettier", "pkg:npm/prettier", "prettier-04e6ad50"),
            ("torch", "pkg:pypi/torch", "torch-29e0051c"),
            ("@earendil-works/pi-coding-agent", "pkg:npm/%40earendil-works/pi-coding-agent", "earendil-works-pi-coding-agent-2d04da43"),
            ("highlight.js", "pkg:npm/highlight.js", "highlight.js-b2f7ccf1"),
            // The value central's own test holds.
            ("foo_bar", "pkg:cargo/foo_bar", "foo-bar-bb7a9a70"),
        ] {
            assert_eq!(technology(name, purl), id);
        }
        let st = stack(&[(".github/workflows/a.yml", "jobs:\n  a:\n    steps:\n      - run: npx prettier@3.8.1\n      - run: npm i -g @corp/cli@1.0.0\n")]);
        assert!(st.deps.len() == 2 && st.deps.values().all(|d| !d.public_candidate));
        assert!(st.candidates().contains("prettier-04e6ad50"));
        // A catalog without a list is asked for neither.
        let withheld = st.withheld(Path::new("/nonexistent"));
        assert!(st.candidates().iter().all(|c| withheld.contains(c)), "{withheld:?}");
    }

    #[test]
    fn the_repositorys_own_python_package_is_no_dependency() {
        let wf = (".github/workflows/a.yml", "jobs:\n  a:\n    steps:\n      - run: pip install my-tool==1.0.0\n");
        for own in [
            ("pyproject.toml", "[project]\nname = \"My_Tool\"\nversion = \"1.0.0\"\n"),
            ("setup.cfg", "[metadata]\nname = my_tool\n"),
            ("setup.py", "from setuptools import setup\nsetup(name='my_tool', version='1.0.0')\n"),
            ("setup.py", "ext = Extension(name='my_tool._speed')\nsetup(ext_modules=[ext], name='my_tool')\n"),
            ("setup.py", "setup(name='my_tool')\n# setup(name='other')\n"),
            ("setup.cfg", "[other]\nname = x\n[metadata]\nname: my-tool\n"),
            ("setup.py", "NAME = \"my-tool\"\nsetup(\n    name=NAME,\n)\n"),
        ] {
            assert!(!stack(&[wf, own]).deps.contains_key("pkg:pypi/my-tool"), "{own:?}");
        }
        assert!(stack(&[wf]).deps.contains_key("pkg:pypi/my-tool"));
        assert!(stack(&[wf, ("tests/fixtures/a/pyproject.toml", "[project]\nname = \"my-tool\"\n")]).deps.contains_key("pkg:pypi/my-tool"), "a fixture's name");
        assert!(stack(&[wf, (".gitattributes", ".github/** linguist-vendored\n")]).deps.is_empty());
    }

    #[test]
    fn a_variable_an_action_or_another_file_may_set_is_unknown() {
        let wf = (".github/workflows/a.yml", "env: {V: 3.8.1}\njobs:\n  a:\n    steps:\n      - uses: ./.github/actions/s\n      - run: npm i -g prettier@$V\n");
        let act = |run: &str| format!("runs:\n  using: composite\n  steps:\n    - shell: bash\n      run: {run}\n");
        assert_eq!(stack(&[wf, (".github/actions/s/action.yml", &act("echo hi"))]).deps.len(), 1);
        assert!(stack(&[wf, (".github/actions/s/action.yml", &act("echo V=9.9.9 >> $GITHUB_ENV"))]).deps.is_empty());
        assert!(stack(&[wf, (".github/actions/s/action.yml", &act("cat versions >> $GITHUB_ENV"))]).deps.is_empty());
        assert!(stack(&[wf, (".github/actions/s/action.yml", &act("cat versions | tee -a $GITHUB_ENV"))]).deps.is_empty());
        for sets in [r#"jq -r '"\(.key)=\(.value)"' v.json"#, "sed 's/^x=//' v.env", "grep = v.env", r"printf '%s=%s\n' V 9.9.9", r#"echo "$K=$W""#] {
            assert!(stack(&[wf, (".github/actions/s/action.yml", &act(&format!("|\n        {sets} >> $GITHUB_ENV")))]).deps.is_empty(), "{sets}");
        }
        let js = |n: &str| format!("runs:\n  steps:\n    - with:\n        script: core.exportVariable('{n}', '9.9.9')\n");
        assert_eq!(["V", "W"].map(|n| stack(&[wf, (".github/actions/s/action.yml", &js(n))]).deps.len()), [0, 1]);
        assert_eq!(stack(&[wf, (".github/actions/s/action.yml", &act("echo \"W=9.9.9\" >> $GITHUB_ENV"))]).deps.len(), 1);
        for sets in ["if [ -f v.env ]; then source v.env; fi", "export $(cat v.env)"] {
            assert!(run(&format!("V=3.8.1\n{sets}\nnpm i -g prettier@$V")).is_empty(), "{sets}");
        }
        for sets in ["declare -r V=3.9.0", "export V=3.9.0 OTHER"] {
            assert!(run(&format!("V=3.8.1\n{sets}\nnpm i -g prettier@$V")).is_empty(), "{sets}");
        }
        assert!(run("V=3.8.1\nsource ./versions.env\nnpm i -g prettier@$V").is_empty());
    }

    #[test]
    fn what_never_runs_is_left_out() {
        for no in ["<#\nnpm i -g x@1.0.0\n#>", "cmds=(\nnpm i -g x@1.0.0\n)", "npm i -g x@1.0.0 --dry-run"] {
            assert!(run(no).is_empty(), "{no}: {:?}", run(no));
        }
        for off in ["false", "${{ false }}"] {
            assert!(at("a.yml", &format!("jobs:\n  a:\n    steps:\n      - if: {off}\n        run: npm i -g x@1.0.0\n")).is_empty());
            assert!(at("a.yml", &format!("jobs:\n  a:\n    if: {off}\n    steps:\n      - run: npm i -g x@1.0.0\n")).is_empty());
        }
    }

    #[test]
    fn a_hostile_file_costs_little() {
        let start = std::time::Instant::now();
        let heredocs = format!("FROM a\nRUN npm i -g x@1.0.0 {}\n", "<<A ".repeat(100_000));
        let continued = format!("FROM a\nRUN npm i -g x@1.0.0 {}\n", "\\\n a".repeat(100_000));
        let copies = format!("a: &a \"npm i x@1.0.0 {}\"\nb: [{}]\n", "x".repeat(50_000), vec!["*a"; 20_000].join(", "));
        assert!(at("a.yml", &copies).is_empty());
        at("Dockerfile", &heredocs);
        let many = |n: usize, f: &dyn Fn(usize) -> String| (0..n).map(f).collect::<String>();
        for (path, text) in [
            ("Dockerfile", format!("FROM a\n{}RUN npm i -g x@1.0.0\n", many(30_000, &|i| format!("ENV A{i}=1\n")))),
            ("Dockerfile", format!("FROM a\nRUN npm i -g x@1.0.0\n{}", many(30_000, &|i| format!("FROM a AS s{i}\nENV A{i}=1\n")))),
            ("a.yml", format!("env:\n{}jobs:\n  a:\n    steps:\n{}", many(30_000, &|i| format!("  V{i}: 1.0.0\n")), "      - run: npm i -g x@1.0.0\n".repeat(15_000))),
            ("a.yml", format!("jobs: {{a: {{steps: [{{run: \"npm i -g x@1.0.0 {}\"}}]}}}}", "${a".repeat(300_000))),
            ("a.yml", format!("jobs: {{a: {{steps: [{{run: \"npm i -g x@1.0.0 {}\"}}]}}}}", "${{ ".repeat(200_000))),
            ("a.yml", format!("jobs:\n  a:\n    steps:\n      - run: |\n          npm i -g x@1.0.0\n{}", many(30_000, &|i| format!("          V{i}=1\n          read x\n")))),
            (".gitlab-ci.yml", format!("before_script: [\"npm i -g x@1.0.0 {}\"]\n{}", "x ".repeat(200_000), many(15_000, &|i| format!("j{i}: {{script: [a]}}\n")))),
        ] {
            at(path, &text);
        }
        assert_eq!(at("Dockerfile", &continued), ["Npm x 1.0.0"]);
        assert!(start.elapsed().as_secs() < 30, "{:?}", start.elapsed());
    }
}
