use crate::cargo::Library;
use crate::protocol::{
    Edit, LintResult, MAX_JSON_BYTES, Unit, check_overlaps, handshake_compiler, handshake_identity,
    replay_event, spacing_rule, whitespace,
};
use crate::transaction::atomic_json;
use crate::workspace::{
    self, Snapshot, assert_no_symlink, canonical, digest, read_regular, relative_path,
    safe_relative,
};
use crate::{Result, VERSION, failure};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::slice;
use std::str;
use std::time::SystemTime;

const SCHEMA: u64 = 1;
const KEPT_WORKSPACES: usize = 16;
const KEPT_RUNS: usize = 4;

// Environment Cargo, rustc, rustup, or Dylint read while building and linting.
const ENVIRONMENT_PREFIXES: [&str; 6] = [
    "CARGO_PROFILE_",
    "CARGO_TARGET_",
    "CARGO_BUILD_",
    "RUSTC",
    "DYLINT_",
    "RUSTUP_TOOLCHAIN",
];

const ENVIRONMENT: [&str; 3] = ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_NET_OFFLINE"];

// Git reads these instead of the repository around the workspace, so HEAD
// alone no longer describes what a build script could observe.
const GIT_OVERRIDES: [&str; 4] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
];

// Build output and tool state inside a lint crate are not compiler inputs.
const UNHASHED_DIRS: [&str; 4] = ["target", ".git", ".statement-spacing", "validation-output"];
const INDEX: &str = "index.json";
const GENERATION: &str = "generation.json";

pub(crate) fn is_digest(value: &str) -> bool {
    return value.len() == 64
        && value
            .bytes()
            .all(|byte| return byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
}

fn key_of(material: &Value) -> Result<String> {
    // serde_json's default map is ordered, so this encoding is canonical.
    return Ok(digest(&serde_json::to_vec(material)?));
}

// Configuration is often a link into a dotfiles checkout, so links are
// followed; the target is still opened without blocking on special files.
fn file_digest(path: &Path) -> Result<Option<String>> {
    return match fs::metadata(path) {
        Ok(_) => Ok(Some(digest(&read_regular(&canonical(path)?)?))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    };
}

fn lossy(path: &Path) -> String {
    return path.to_string_lossy().into_owned();
}

/// The process environment, as the compiler runs will inherit it.
pub(crate) fn process_environment() -> BTreeMap<String, String> {
    return env::vars_os()
        .map(|(name, value)| {
            return (
                name.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            );
        })
        .collect();
}

fn build_environment(environment: &BTreeMap<String, String>) -> Map<String, Value> {
    return environment
        .iter()
        .filter(|(name, _)| {
            return ENVIRONMENT.contains(&name.as_str())
                || ENVIRONMENT_PREFIXES
                    .iter()
                    .any(|prefix| return name.starts_with(prefix));
        })
        .map(|(name, value)| return (name.clone(), value.clone().into()))
        .collect();
}

/// A Cargo `--target` naming a JSON specification is an input like any source.
fn target_spec(root: &Path, target: Option<&str>) -> Result<Option<String>> {
    let Some(target) = target.filter(|target| {
        return Path::new(target)
            .extension()
            .is_some_and(|extension| return extension == "json");
    }) else {
        return Ok(None);
    };

    return file_digest(&root.join(target));
}

pub(crate) struct Material {
    value: Value,
    git_head: Option<String>,
    binary: Option<Value>,
    workspace_tier: bool,
}

pub(crate) struct Inputs<'run> {
    pub(crate) cargo: &'run str,
    pub(crate) library: &'run Library,
    pub(crate) root: &'run Path,
    pub(crate) coverage: &'run Value,
    pub(crate) formatter: &'run Value,
    pub(crate) offline: bool,
    pub(crate) target: Option<&'run str>,
    pub(crate) environment: &'run BTreeMap<String, String>,
}

impl Material {
    /// Collects every input that can change lint results for unchanged sources.
    ///
    /// # Errors
    ///
    /// Fails when a library, configuration, or target input cannot be read,
    /// so its identity cannot be established.
    pub(crate) fn new(inputs: &Inputs<'_>) -> Result<Self> {
        let root = inputs.root;
        let mut workspace_tier = true;
        let (library, binary) = match inputs.library {
            Library::Binary(path) => {
                let sha256 = digest(&read_regular(path)?);

                (
                    json!({"kind": "binary", "path": lossy(path), "sha256": sha256}),
                    Some(json!({"path": lossy(path), "sha256": sha256})),
                )
            }
            Library::Source { path, .. } => (
                json!({"kind": "source", "path": lossy(path), "digest": source_digest(slice::from_ref(path))?}),
                None,
            ),
            Library::Metadata => {
                let manifest: toml::Value =
                    toml::from_str(str::from_utf8(&read_regular(&root.join("Cargo.toml"))?)?)?;
                let (paths, floating) = metadata_libraries(&manifest, root)?;
                workspace_tier &= !floating;

                (
                    json!({
                        "kind": "metadata",
                        "manifest_dylint": manifest_dylint(&manifest)?,
                        "cargo_lock_sha256": file_digest(&root.join("Cargo.lock"))?,
                        "local_libraries": paths.iter().map(|path| return lossy(path)).collect::<Vec<_>>(),
                        "local_digest": source_digest(&paths)?,
                    }),
                    None,
                )
            }
            Library::Git => {
                // A floating repository can move without any local input changing.
                workspace_tier = false;

                (json!({"kind": "git"}), None)
            }
        };

        let cargo_config =
            workspace::cargo_home().map_or(Ok(Value::Null), |home| -> Result<Value> {
                return Ok(json!({
                    "config.toml": file_digest(&home.join("config.toml"))?,
                    "config": file_digest(&home.join("config"))?,
                }));
            })?;

        workspace_tier &= GIT_OVERRIDES
            .iter()
            .all(|name| return !inputs.environment.contains_key(*name));

        // An unreadable repository may be on any commit, so only the probe
        // tier, which Cargo's own freshness guards, remains usable.
        let head = git_head(root);
        workspace_tier &= head.is_ok();
        let git_head = head.ok().flatten();

        return Ok(Self {
            value: json!({
                "schema": SCHEMA,
                "cli_version": VERSION,
                "cargo": inputs.cargo,
                "library": library,
                "dylint_toml_sha256": file_digest(&root.join("dylint.toml"))?.unwrap_or_else(|| return "none".into()),
                "cargo_home_config": cargo_config,
                "target_spec_sha256": target_spec(root, inputs.target)?,
                "offline": inputs.offline,
                "coverage": inputs.coverage,
                "formatter": inputs.formatter,
                "env": build_environment(inputs.environment),
            }),
            git_head,
            binary,
            workspace_tier,
        });
    }

    pub(crate) fn binary(&self) -> Option<&Value> {
        return self.binary.as_ref();
    }

    /// The whole-workspace result key, or `None` when an input it depends on
    /// cannot be bounded locally.
    pub(crate) fn workspace_key(&self, root: &Path) -> Result<Option<String>> {
        if !self.workspace_tier {
            return Ok(None);
        }

        let mut material = self.value.clone();
        if let Some(map) = material.as_object_mut() {
            map.insert("tier".into(), "workspace".into());
            map.insert("git_head".into(), json!(self.git_head));
            map.insert("workspace_root".into(), lossy(root).into());
        }

        return key_of(&material).map(Some);
    }

    // Cargo already tracks the inputs that make a unit stale, so HEAD is left
    // out: a new commit must not force every workspace crate to rebuild.
    pub(crate) fn run_key(&self, root: &Path) -> Result<String> {
        let mut material = self.value.clone();
        if let Some(map) = material.as_object_mut() {
            map.insert("tier".into(), "run".into());
            map.insert("workspace_root".into(), lossy(root).into());
        }

        return key_of(&material);
    }
}

fn dylint_sections(manifest: &toml::Value) -> impl Iterator<Item = &toml::Value> {
    return ["workspace", "package"].into_iter().filter_map(|table| {
        return manifest
            .get(table)
            .and_then(|table| return table.get("metadata"))
            .and_then(|metadata| return metadata.get("dylint"));
    });
}

fn manifest_dylint(manifest: &toml::Value) -> Result<Value> {
    let section = |table: &str| -> Result<Value> {
        return manifest
            .get(table)
            .and_then(|table| return table.get("metadata"))
            .and_then(|metadata| return metadata.get("dylint"))
            .map_or(Ok(Value::Null), |dylint| {
                return Ok(serde_json::to_value(dylint)?);
            });
    };

    return Ok(json!({"workspace": section("workspace")?, "package": section("package")?}));
}

/// Local library directories named by Dylint metadata, and whether any
/// library follows a Git branch instead of a pinned revision or tag.
fn metadata_libraries(manifest: &toml::Value, root: &Path) -> Result<(Vec<PathBuf>, bool)> {
    let mut paths = Vec::new();
    let mut floating = false;
    for library in dylint_sections(manifest)
        .filter_map(|dylint| return dylint.get("libraries"))
        .filter_map(toml::Value::as_array)
        .flatten()
    {
        if let Some(path) = library.get("path").and_then(toml::Value::as_str) {
            paths.push(canonical(&root.join(path))?);
        } else if library.get("git").is_some() {
            floating |= library.get("rev").is_none() && library.get("tag").is_none();
        } else {
            floating = true;
        }
    }

    return Ok((paths, floating));
}

fn hash_file(path: &Path, files: &mut BTreeMap<PathBuf, String>) -> Result<()> {
    let info = fs::symlink_metadata(path)?;

    let hash = if info.file_type().is_symlink() {
        // The link and, for a file, what it reaches are both inputs.
        let target = fs::read_link(path)?;
        let reached = match fs::metadata(path) {
            Ok(info) if info.is_file() => digest(&read_regular(&canonical(path)?)?),
            _ => String::new(),
        };

        digest(format!("{}\0{reached}", target.to_string_lossy()).as_bytes())
    } else {
        digest(&read_regular(path)?)
    };
    files.insert(path.to_path_buf(), hash);
    return Ok(());
}

fn dependency_tables(value: &toml::Value) -> Vec<&toml::Value> {
    return ["dependencies", "build-dependencies", "dev-dependencies"]
        .into_iter()
        .filter_map(|name| return value.get(name)?.as_table())
        .flat_map(|table| return table.values())
        .collect();
}

fn path_dependencies(manifest: &toml::Value) -> Vec<&str> {
    let mut dependencies = dependency_tables(manifest);
    for target in manifest
        .get("target")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flat_map(|targets| return targets.values())
    {
        dependencies.extend(dependency_tables(target));
    }

    if let Some(workspace) = manifest.get("workspace") {
        dependencies.extend(
            workspace
                .get("dependencies")
                .and_then(toml::Value::as_table)
                .into_iter()
                .flat_map(|table| return table.values()),
        );
    }

    return dependencies
        .into_iter()
        .filter_map(|dependency| return dependency.get("path")?.as_str())
        .collect();
}

/// Digests every regular file of the given crate directories and of their
/// path dependencies, so sources outside `src/`, custom target paths,
/// `include_str!` inputs, and local Cargo configuration are all covered.
/// Files are opened without following links or blocking on special files.
///
/// # Errors
///
/// Fails when a directory cannot be walked or a file is not regular.
pub(crate) fn source_digest(directories: &[PathBuf]) -> Result<String> {
    let mut files = BTreeMap::new();
    let mut visited = BTreeSet::new();
    let mut crates = directories
        .iter()
        .map(|directory| return canonical(directory))
        .collect::<Result<Vec<_>>>()?;

    while let Some(crate_dir) = crates.pop() {
        if !visited.insert(crate_dir.clone()) {
            continue;
        }

        let mut directories = vec![crate_dir.clone()];
        while let Some(directory) = directories.pop() {
            for entry in fs::read_dir(&directory)? {
                let entry = entry?;
                let path = entry.path();
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    if !UNHASHED_DIRS
                        .iter()
                        .any(|name| return entry.file_name() == **name)
                    {
                        directories.push(path);
                    }

                    continue;
                }

                hash_file(&path, &mut files)?;

                if !kind.is_symlink() && entry.file_name() == "Cargo.toml" {
                    let manifest: toml::Value =
                        toml::from_str(str::from_utf8(&read_regular(&path)?)?)?;

                    let parent = path
                        .parent()
                        .ok_or_else(|| return failure("Cargo manifest has no parent directory"))?;

                    for dependency in path_dependencies(&manifest) {
                        crates.push(canonical(&parent.join(dependency))?);
                    }
                }
            }
        }
    }

    let mut hasher = Sha256::new();

    for (path, hash) in files {
        hasher.update(path.as_os_str().as_encoded_bytes());
        hasher.update([0]);
        hasher.update(hash.as_bytes());
        hasher.update([0]);
    }
    return Ok(format!("{:x}", hasher.finalize()));
}

fn read_optional(path: &Path) -> Result<Option<String>> {
    return match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    };
}

/// Identifies the checked-out commit and branch of the repository around
/// `root` without running Git: both the symbolic ref and the commit it
/// resolves to, since a branch switch at the same commit can still change
/// what build scripts observe.
///
/// # Errors
///
/// Fails when a repository exists but its HEAD cannot be resolved.
pub(crate) fn git_head(root: &Path) -> Result<Option<String>> {
    let Some(marker) = root
        .ancestors()
        .map(|directory| return directory.join(".git"))
        .find(|marker| return fs::symlink_metadata(marker).is_ok())
    else {
        return Ok(None);
    };
    let git_dir = if marker.is_dir() {
        marker
    } else {
        let link = fs::read_to_string(&marker)?;
        let target = link
            .lines()
            .next()
            .and_then(|line| return line.strip_prefix("gitdir:"))
            .ok_or_else(|| return failure("invalid .git file"))?
            .trim();

        marker
            .parent()
            .ok_or_else(|| return failure("invalid .git file"))?
            .join(target)
    };

    let common_dir = read_optional(&git_dir.join("commondir"))?.map_or_else(
        || return git_dir.clone(),
        |common| return git_dir.join(common.trim()),
    );

    let head = fs::read_to_string(git_dir.join("HEAD"))?;
    let head = head.trim();
    let Some(reference) = head.strip_prefix("ref:").map(str::trim) else {
        return Ok(Some(head.to_owned()));
    };
    if reference == "refs/heads/.invalid" {
        // Reftable keeps refs in binary tables; their list changes with every update.
        let tables = fs::read(common_dir.join("reftable/tables.list"))?;
        return Ok(Some(format!("reftable:{}", digest(&tables))));
    }

    let resolved = 'resolved: {
        for directory in [&git_dir, &common_dir] {
            if let Some(oid) = read_optional(&directory.join(reference))? {
                break 'resolved oid.trim().to_owned();
            }
        }

        if let Some(packed) = read_optional(&common_dir.join("packed-refs"))? {
            for line in packed.lines() {
                if let Some((oid, name)) = line.split_once(' ')
                    && !line.starts_with(['#', '^'])
                    && name.trim() == reference
                {
                    break 'resolved oid.to_owned();
                }
            }
        }

        "unborn".to_owned()
    };

    return Ok(Some(format!("ref: {reference}\n{resolved}")));
}

/// A private Tier 1 identity of a snapshot: unlike the public report
/// fingerprint, it also covers modes, sizes, and symlink targets.
///
/// # Errors
///
/// Fails when the snapshot cannot be encoded.
pub(crate) fn snapshot_fingerprint(snapshot: &Snapshot) -> Result<String> {
    let entries: Vec<Value> = snapshot
        .iter()
        .map(|(name, state)| {
            return json!([
                name,
                state.digest,
                state.mode,
                state.size,
                state.link.as_deref().map(lossy),
            ]);
        })
        .collect();
    return key_of(&Value::Array(entries));
}

pub(crate) struct WorkspaceEntry {
    library: Value,
    library_binary: Option<Value>,
    findings: Vec<Value>,
    edits: Vec<Edit>,
    checked_files: Vec<String>,
    skipped_boundaries: u64,
    token_hashes: BTreeMap<String, String>,
}

impl WorkspaceEntry {
    pub(crate) fn new(result: &LintResult, library: Value, library_binary: Option<Value>) -> Self {
        return Self {
            library,
            library_binary,
            findings: result.findings.clone(),
            edits: result.edits.clone(),
            checked_files: result.checked_files.clone(),
            skipped_boundaries: result.skipped_boundaries,
            token_hashes: result.token_hashes.clone(),
        };
    }

    pub(crate) fn clean(
        result: &LintResult,
        library: Value,
        library_binary: Option<Value>,
    ) -> Self {
        return Self {
            library,
            library_binary,
            findings: Vec::new(),
            edits: Vec::new(),
            checked_files: result.checked_files.clone(),
            skipped_boundaries: result.skipped_boundaries,
            token_hashes: result.token_hashes.clone(),
        };
    }

    pub(crate) fn is_clean(&self) -> bool {
        return self.findings.is_empty() && self.edits.is_empty();
    }

    pub(crate) fn library(&self) -> &Value {
        return &self.library;
    }

    pub(crate) fn library_binary(&self) -> Option<&Value> {
        return self.library_binary.as_ref();
    }

    pub(crate) fn into_result(self) -> LintResult {
        return LintResult {
            findings: self.findings,
            edits: self.edits,
            checked_files: self.checked_files,
            artifacts: Vec::new(),
            run_id: String::new(),
            skipped_boundaries: self.skipped_boundaries,
            token_hashes: self.token_hashes,
            cacheable: true,
            pending_probes: None,
        };
    }

    fn to_json(&self, key: &str, fingerprint: &str) -> Result<Value> {
        let edits = self
            .edits
            .iter()
            .map(|edit| {
                return Ok(json!({
                    "relative": edit.relative, "start": edit.start, "end": edit.end,
                    "before": str::from_utf8(&edit.before)?, "after": str::from_utf8(&edit.after)?,
                    "rule": edit.rule,
                }));
            })
            .collect::<Result<Vec<_>>>()?;

        return Ok(json!({
            "schema": SCHEMA,
            "cache_key": key,
            "source_fingerprint": fingerprint,
            "library": self.library,
            "library_binary": self.library_binary,
            "findings": self.findings,
            "edits": edits,
            "checked_files": self.checked_files,
            "skipped_boundaries": self.skipped_boundaries,
            "token_hashes": self.token_hashes,
        }));
    }

    fn parse(
        value: &Value,
        key: &str,
        fingerprint: &str,
        root: &Path,
        binary: Option<&Value>,
    ) -> Option<Self> {
        if value.get("schema")?.as_u64()? != SCHEMA
            || value.get("cache_key")?.as_str()? != key
            || value.get("source_fingerprint")?.as_str()? != fingerprint
        {
            return None;
        }

        let library_binary = value
            .get("library_binary")
            .filter(|value| return !value.is_null());
        let library = value.get("library")?;

        if library_binary != binary
            || library.get("version")?.as_str()? != VERSION
            || handshake_compiler(library).is_none()
        {
            return None;
        }

        let findings = value.get("findings")?.as_array()?;
        for finding in findings {
            finding.get("fixable")?.as_bool()?;
            if !spacing_rule(finding.get("rule")?.as_str()?) {
                return None;
            }
        }

        let token_hashes = value
            .get("token_hashes")?
            .as_object()?
            .iter()
            .map(|(name, hash)| {
                return Some((
                    name.clone(),
                    hash.as_str()
                        .filter(|hash| return is_digest(hash))?
                        .to_owned(),
                ));
            })
            .collect::<Option<BTreeMap<_, _>>>()?;
        let checked_files = value
            .get("checked_files")?
            .as_array()?
            .iter()
            .map(|name| return name.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()?;

        // A verified run fingerprints exactly the files it checked.
        if checked_files.is_empty()
            || checked_files.len() != token_hashes.len()
            || !checked_files
                .iter()
                .all(|name| return token_hashes.contains_key(name))
        {
            return None;
        }

        let mut edits = value
            .get("edits")?
            .as_array()?
            .iter()
            .map(parse_edit)
            .collect::<Option<Vec<_>>>()?;
        edits.sort_by(|left, right| {
            return (&left.relative, left.start, left.end).cmp(&(
                &right.relative,
                right.start,
                right.end,
            ));
        });
        check_overlaps(&edits).ok()?;

        // A tampered entry must never inject an edit: every cached edit is
        // rechecked against the bytes on disk, exactly as a fresh suggestion.
        let mut contents = HashMap::new();

        for edit in &edits {
            if !token_hashes.contains_key(&edit.relative) {
                return None;
            }

            if !contents.contains_key(&edit.relative) {
                let path = root.join(safe_relative(&edit.relative).ok()?);
                assert_no_symlink(root, &path).ok()?;
                contents.insert(edit.relative.clone(), read_regular(&path).ok()?);
            }

            if contents.get(&edit.relative)?.get(edit.start..edit.end)? != edit.before.as_slice() {
                return None;
            }
        }

        return Some(Self {
            library: library.clone(),
            library_binary: library_binary.cloned(),
            findings: findings.clone(),
            edits,
            checked_files,
            skipped_boundaries: value.get("skipped_boundaries")?.as_u64()?,
            token_hashes,
        });
    }
}

fn parse_edit(value: &Value) -> Option<Edit> {
    let text = |field: &str| return value.get(field)?.as_str();
    let offset = |field: &str| return usize::try_from(value.get(field)?.as_u64()?).ok();
    let relative = text("relative")?;
    let (start, end) = (offset("start")?, offset("end")?);
    let before = text("before")?.as_bytes();
    let after = text("after")?.as_bytes();

    if start > end
        || end - start != before.len()
        || !relative.ends_with(".rs")
        || !whitespace(before)
        || !whitespace(after)
        || !spacing_rule(text("rule")?)
    {
        return None;
    }
    return Some(Edit {
        relative: relative.to_owned(),
        start,
        end,
        before: before.to_vec(),
        after: after.to_vec(),
        rule: text("rule")?.to_owned(),
    });
}

fn modified(path: &Path) -> Option<SystemTime> {
    return fs::symlink_metadata(path).ok()?.modified().ok();
}

fn remove(path: &Path, directory: bool) -> Result<()> {
    let removed = if directory {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };

    // Another run sharing the target directory may evict the same entry first.
    return match removed {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    };
}

fn evict(directory: &Path, keep: usize, directories: bool) -> Result<()> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };

    let mut candidates = Vec::new();

    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        let wanted = if directories {
            kind.is_dir()
        } else {
            !kind.is_dir()
                && !kind.is_symlink()
                && path
                    .extension()
                    .is_some_and(|extension| return extension == "json")
        };

        if wanted && let Some(time) = modified(&path) {
            candidates.push((time, path));
        }
    }

    candidates.sort_by(|left, right| return right.cmp(left));
    for (_, path) in candidates.into_iter().skip(keep) {
        remove(&path, directories)?;
    }
    return Ok(());
}

fn read_json(path: &Path) -> Option<Value> {
    let info = fs::symlink_metadata(path).ok()?;
    if !info.is_file() || info.len() > MAX_JSON_BYTES {
        return None;
    }
    return serde_json::from_slice(&fs::read(path).ok()?).ok();
}

pub(crate) struct Store {
    directory: PathBuf,
}

impl Store {
    pub(crate) fn new(target: &Path) -> Self {
        return Self {
            directory: target.join("cache/v1"),
        };
    }

    fn workspace_path(&self, key: &str) -> PathBuf {
        return self
            .directory
            .join("workspaces")
            .join(format!("{key}.json"));
    }

    pub(crate) fn load_workspace(
        &self,
        key: &str,
        fingerprint: &str,
        root: &Path,
        binary: Option<&Value>,
    ) -> Option<WorkspaceEntry> {
        let value = read_json(&self.workspace_path(key))?;

        return WorkspaceEntry::parse(&value, key, fingerprint, root, binary);
    }

    pub(crate) fn save_workspace(
        &self,
        key: &str,
        fingerprint: &str,
        entry: &WorkspaceEntry,
    ) -> Result<()> {
        let path = self.workspace_path(key);
        let directory = path
            .parent()
            .ok_or_else(|| return failure("invalid workspace cache path"))?;

        fs::create_dir_all(directory)?;

        atomic_json(&path, &entry.to_json(key, fingerprint)?)?;

        return evict(directory, KEPT_WORKSPACES, false);
    }

    pub(crate) fn probes(&self, run_key: String, metadata: &Value) -> ProbeStore {
        let members = metadata
            .get("workspace_members")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        let members = metadata
            .get("packages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|package| {
                return package
                    .get("id")
                    .is_some_and(|id| return members.contains(id));
            })
            .filter_map(|package| {
                let text = |field: &str| {
                    return package
                        .get(field)
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                };
                return text("id").zip(text("name"));
            })
            .collect();

        let directory = self.directory.join("probes").join(&run_key);
        let generation = read_json(&directory.join(GENERATION))
            .filter(|value| return value.get("schema").and_then(Value::as_u64) == Some(SCHEMA))
            .and_then(|value| return value.get("generation")?.as_u64())
            .unwrap_or(0);

        return ProbeStore {
            directory,
            run_key,
            members,
            generation: Cell::new(generation),
        };
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct IndexEntry {
    artifacts: Vec<String>,
    probes: Vec<String>,
}

pub(crate) struct Update {
    units: BTreeMap<String, IndexEntry>,
    probes: Vec<(String, Value)>,
}

pub(crate) enum Plan {
    Stale,
    Ready {
        reused: Vec<Value>,
        update: Option<Update>,
    },
}

pub(crate) struct ProbeStore {
    pub(crate) run_key: String,
    pub(crate) members: BTreeMap<String, String>,
    directory: PathBuf,
    generation: Cell<u64>,
}

pub(crate) struct ProbeContext<'run> {
    pub(crate) store: &'run ProbeStore,
    pub(crate) snapshot: &'run Snapshot,
}

impl ProbeStore {
    /// The run id compiler units record: Cargo reruns a unit whenever it changes.
    pub(crate) fn run_id(&self) -> String {
        return format!("{}:g{}", self.run_key, self.generation.get());
    }

    /// Discards every stored probe and moves to a run id no unit has seen, so
    /// the next run recompiles every unit and seeds the new generation.
    ///
    /// # Errors
    ///
    /// Fails when the old probes cannot be removed or the generation saved.
    pub(crate) fn advance(&self) -> Result<()> {
        let next = self
            .generation
            .get()
            .checked_add(1)
            .ok_or_else(|| return failure("probe cache generation overflowed"))?;

        remove(&self.directory, true)?;
        fs::create_dir_all(&self.directory)?;
        atomic_json(
            &self.directory.join(GENERATION),
            &json!({"schema": SCHEMA, "generation": next}),
        )?;

        self.generation.set(next);
        return Ok(());
    }

    fn index(&self) -> BTreeMap<String, IndexEntry> {
        let Some(index) = read_json(&self.directory.join(INDEX)) else {
            return BTreeMap::new();
        };
        if index.get("schema").and_then(Value::as_u64) != Some(SCHEMA)
            || index.get("run_id").and_then(Value::as_str) != Some(&self.run_id())
        {
            return BTreeMap::new();
        }

        let strings = |value: Option<&Value>| {
            return value?
                .as_array()?
                .iter()
                .map(|item| return item.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>();
        };

        return index
            .get("units")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter_map(|(key, entry)| {
                let probes = strings(entry.get("probes"))?;
                if !probes.iter().all(|id| return is_digest(id)) {
                    return None;
                }
                return Some((
                    key.clone(),
                    IndexEntry {
                        artifacts: strings(entry.get("artifacts"))?,
                        probes,
                    },
                ));
            })
            .collect();
    }

    fn probe(&self, id: &str) -> Option<Value> {
        return read_json(&self.directory.join(format!("{id}.json")));
    }

    /// Publishes a verified run's probes for later runs to reuse.
    ///
    /// # Errors
    ///
    /// Fails when the store cannot be written.
    pub(crate) fn commit(&self, update: Update) -> Result<()> {
        fs::create_dir_all(&self.directory)?;

        let referenced: BTreeSet<&str> = update
            .units
            .values()
            .flat_map(|entry| return entry.probes.iter().map(String::as_str))
            .collect();

        for (id, probe) in &update.probes {
            if referenced.contains(id.as_str()) {
                atomic_json(&self.directory.join(format!("{id}.json")), probe)?;
            }
        }

        let units: Map<String, Value> = update
            .units
            .iter()
            .map(|(key, entry)| {
                return (
                    key.clone(),
                    json!({"artifacts": entry.artifacts, "probes": entry.probes}),
                );
            })
            .collect();

        atomic_json(
            &self.directory.join(INDEX),
            &json!({"schema": SCHEMA, "run_id": self.run_id(), "units": units}),
        )?;

        for entry in fs::read_dir(&self.directory)? {
            let path = entry?.path();
            let stale = path
                .extension()
                .is_some_and(|extension| return extension == "json")
                && path
                    .file_stem()
                    .and_then(|stem| return stem.to_str())
                    .is_some_and(|stem| return is_digest(stem) && !referenced.contains(stem));

            if stale {
                remove(&path, false)?;
            }
        }

        return self
            .directory
            .parent()
            .map_or(Ok(()), |runs| return evict(runs, KEPT_RUNS, true));
    }
}

/// Whether a run's result may be stored: only a complete, successful Cargo
/// build whose every unit reported a well-formed probe.
pub(crate) fn run_cacheable(
    exit_code: i32,
    build_succeeded: bool,
    malformed_units: bool,
    probes: &[Value],
) -> bool {
    return exit_code == 0
        && build_succeeded
        && !malformed_units
        && !probes.is_empty()
        && probes.iter().all(is_unit_probe);
}

fn strings(value: Option<&Value>) -> Option<Vec<&str>> {
    return value?
        .as_array()?
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<_>>>();
}

fn digest_map(data: &Value, field: &str) -> Option<BTreeSet<String>> {
    let map = data.get(field)?.as_object()?;
    if !map
        .values()
        .all(|hash| return hash.as_str().is_some_and(is_digest))
    {
        return None;
    }
    return Some(map.keys().cloned().collect());
}

// Every checked file carries exactly one token fingerprint and one digest.
fn consistent_files(data: &Value) -> bool {
    let Some(files) = strings(data.get("files")) else {
        return false;
    };
    let names: BTreeSet<String> = files.iter().map(|name| return (*name).to_owned()).collect();

    return names.len() == files.len()
        && digest_map(data, "token_hashes").as_ref() == Some(&names)
        && digest_map(data, "file_digests").as_ref() == Some(&names);
}

pub(crate) fn is_unit_probe(data: &Value) -> bool {
    return probe_key(data).is_some()
        && data
            .get("unit_id")
            .and_then(Value::as_str)
            .is_some_and(is_digest)
        && consistent_files(data)
        && data.get("diagnostics").is_some_and(Value::is_array);
}

// Cargo reports `profile.test = true` for `harness = false` benches and tests
// even though rustc compiles them with `opts.test = false`; `unit_id` and
// `signature` still separate test and non-test builds of the same target.
fn unit_key(package: Option<&str>, crate_name: &str, crate_types: &[&str]) -> String {
    return json!([package, crate_name, crate_types]).to_string();
}

fn probe_key(data: &Value) -> Option<String> {
    let package = match data.get("pkg_name") {
        None | Some(Value::Null) => None,
        Some(name) => Some(name.as_str()?),
    };

    data.get("is_test")?.as_bool()?;
    let crate_types = strings(data.get("crate_types")).filter(|types| return !types.is_empty())?;

    return Some(unit_key(
        package,
        data.get("crate_name")?.as_str()?,
        &crate_types,
    ));
}

fn signature(unit: &Unit) -> String {
    return json!([
        unit.package_id,
        unit.kinds,
        unit.crate_types,
        unit.target_name,
        unit.is_test
    ])
    .to_string();
}

fn sources_match(data: &Value, root: &Path, snapshot: &Snapshot) -> Option<()> {
    let digests = data.get("file_digests")?.as_object()?;

    for (name, expected) in digests {
        let expected = expected.as_str()?;
        let (path, relative) = relative_path(root, Path::new(name)).ok()?;
        let actual = match snapshot.get(&relative) {
            Some(state) if state.link.is_none() => state.digest.clone(),
            Some(_) => return None,
            None => {
                assert_no_symlink(root, &path).ok()?;

                digest(&read_regular(&path).ok()?)
            }
        };

        if actual != expected {
            return None;
        }
    }

    return Some(());
}

fn reusable(
    data: &Value,
    id: &str,
    key: &str,
    compiler: &mut Option<String>,
    context: &ProbeContext<'_>,
    root: &Path,
) -> bool {
    let Some(actual) = handshake_compiler(data) else {
        return false;
    };

    if compiler
        .as_deref()
        .is_some_and(|expected| return expected != actual)
    {
        return false;
    }

    compiler.get_or_insert_with(|| return actual.to_owned());

    return handshake_identity(data, &context.store.run_id())
        && is_unit_probe(data)
        && data.get("unit_id").and_then(Value::as_str) == Some(id)
        && probe_key(data).as_deref() == Some(key)
        && data
            .get("diagnostics")
            .and_then(Value::as_array)
            .is_some_and(|items| {
                return items.iter().all(|item| return replay_event(item).is_some());
            })
        && sources_match(data, root, context.snapshot).is_some();
}

/// Matches this run's fresh probes and the stored probes of units Cargo
/// skipped to the exact set of units Cargo reported.
///
/// # Errors
///
/// Fails when a rebuilt unit reported no probe or a probe came from another run.
pub(crate) fn plan(
    context: &ProbeContext<'_>,
    root: &Path,
    units: &[Unit],
    fresh: &[Value],
    invocation: &str,
    compiler: Option<&str>,
    full_run: bool,
) -> Result<Plan> {
    let mut produced = BTreeMap::<String, Vec<(&str, &Value)>>::new();

    for data in fresh {
        let (Some(key), Some(id), true) = (
            probe_key(data),
            data.get("unit_id").and_then(Value::as_str),
            is_unit_probe(data),
        ) else {
            // A library without per-unit probes says nothing about units Cargo skipped.
            return Ok(if units.iter().any(|unit| return unit.fresh) {
                Plan::Stale
            } else {
                Plan::Ready {
                    reused: Vec::new(),
                    update: None,
                }
            });
        };

        if data.get("invocation_id").and_then(Value::as_str) != Some(invocation) {
            return Err(failure(
                "Dylint handshake identity or run nonce did not match",
            ));
        }

        produced.entry(key).or_default().push((id, data));
    }

    let mut groups = BTreeMap::<String, Vec<&Unit>>::new();

    for unit in units {
        let crate_types: Vec<_> = unit.crate_types.iter().map(String::as_str).collect();
        groups
            .entry(unit_key(
                Some(&unit.pkg_name),
                &unit.crate_name,
                &crate_types,
            ))
            .or_default()
            .push(unit);
    }

    // A probe that no reported unit accounts for means the unit list is incomplete.
    if produced.keys().any(|key| return !groups.contains_key(key)) {
        return Ok(Plan::Stale);
    }

    let previous = context.store.index();
    let mut index = if full_run {
        BTreeMap::new()
    } else {
        previous.clone()
    };

    let mut compiler = compiler
        .or_else(|| return fresh.first().and_then(handshake_compiler))
        .map(str::to_owned);

    let mut reused = Vec::new();
    let mut written = Vec::new();
    let mut seen = BTreeSet::new();

    for (key, group) in &groups {
        let made = produced.get(key).map_or(&[][..], Vec::as_slice);
        let scripts = group
            .iter()
            .filter(|unit| return unit.custom_build())
            .count();

        // Build scripts may run without a probe, so their count proves
        // nothing; never let them stand in for another target's probe.
        if scripts != 0 && scripts != group.len() {
            return Ok(Plan::Stale);
        }

        let build_scripts = scripts != 0;
        let rebuilt = group.iter().filter(|unit| return !unit.fresh).count();
        let skipped = group.len() - rebuilt;

        if made.len() < rebuilt && !build_scripts {
            let name = group
                .first()
                .map_or("", |unit| return unit.crate_name.as_str());

            return Err(failure(format!(
                "statement_spacing did not report a fresh compiler run for {name}; cached diagnostics are not accepted as verification"
            )));
        }

        if made.len() > rebuilt {
            return Ok(Plan::Stale);
        }

        let mut artifacts: Vec<_> = group.iter().map(|unit| return signature(unit)).collect();
        artifacts.sort_unstable();

        let mut probes: Vec<_> = made.iter().map(|(id, _)| return (*id).to_owned()).collect();

        if skipped > 0 {
            let Some(entry) = previous
                .get(key)
                .filter(|entry| return entry.artifacts == artifacts)
            else {
                return Ok(Plan::Stale);
            };
            let candidates: Vec<_> = entry
                .probes
                .iter()
                .filter(|id| return !probes.contains(id))
                .cloned()
                .collect();

            // Units sharing a key are told apart only by count: every skipped
            // unit needs exactly one cached probe that no rebuilt unit claimed.
            let accounted = if build_scripts {
                candidates.len() <= skipped
            } else {
                candidates.len() == skipped
            };

            if !accounted {
                return Ok(Plan::Stale);
            }

            for id in candidates {
                let Some(data) = context.store.probe(&id) else {
                    return Ok(Plan::Stale);
                };
                if !reusable(&data, &id, key, &mut compiler, context, root) {
                    return Ok(Plan::Stale);
                }

                probes.push(id);
                reused.push(data);
            }
        }

        // One probe describes one unit; a shared id would hide a missing one.
        for id in &probes {
            if !seen.insert(id.clone()) {
                return Ok(Plan::Stale);
            }
        }

        probes.sort_unstable();
        written.extend(
            made.iter()
                .map(|(id, data)| return ((*id).to_owned(), (*data).clone())),
        );

        index.insert(key.clone(), IndexEntry { artifacts, probes });
    }

    return Ok(Plan::Ready {
        reused,
        update: Some(Update {
            units: index,
            probes: written,
        }),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Collector, crate_classes};
    use crate::workspace::FileState;
    #[cfg(windows)]
    use std::os::windows::fs::OpenOptionsExt;
    use std::slice;
    use std::time::Duration;
    #[cfg(windows)]
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES,
    };

    const COMPILER: &str = "rustc 1.0.0-nightly\ncommit-hash: fixture\n";
    const SOURCE: &[u8] = b"fn one() {\n    let a = 1;\n    run(a);\n}\n";

    fn set_directory_modified(directory: &Path, time: SystemTime) -> Result<()> {
        let mut options = fs::File::options();
        options.read(true);
        // Windows opens a directory handle only with backup semantics, and setting its
        // timestamps needs write-attributes access.
        #[cfg(windows)]
        options
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
        options.open(directory)?.set_modified(time)?;
        return Ok(());
    }

    struct Fixture {
        _temporary: tempfile::TempDir,
        root: PathBuf,
        store: ProbeStore,
    }

    impl Fixture {
        fn new() -> Result<Self> {
            let temporary = tempfile::tempdir()?;
            let root = canonical(temporary.path())?.join("workspace");
            fs::create_dir_all(root.join("src"))?;
            fs::write(root.join("src/lib.rs"), SOURCE)?;
            fs::write(root.join("src/main.rs"), b"fn main() {}\n")?;
            let store = Store::new(&root.join("target/statement-spacing"));
            let metadata = json!({
                "workspace_members": ["demo-id"],
                "packages": [{"id": "demo-id", "name": "demo"}, {"id": "other", "name": "other"}],
            });
            let store = store.probes(digest(b"run"), &metadata);

            return Ok(Self {
                _temporary: temporary,
                root,
                store,
            });
        }

        fn path(&self, relative: &str) -> String {
            return lossy(&self.root.join(relative));
        }

        fn snapshot(&self) -> Result<Snapshot> {
            let mut snapshot = Snapshot::new();
            for name in ["src/lib.rs", "src/main.rs"] {
                let data = fs::read(self.root.join(name))?;
                snapshot.insert(
                    name.to_owned(),
                    FileState {
                        digest: digest(&data),
                        mode: 0o644,
                        size: data.len() as u64,
                        link: None,
                    },
                );
            }
            return Ok(snapshot);
        }

        // The probe the lint writes for `unit` when it checks `file`.
        fn probe(&self, seed: &str, unit: &Unit, file: &str, invocation: &str) -> Result<Value> {
            let path = self.path(file);
            let data = fs::read(&path)?;

            return Ok(json!({
                "schema": 1, "library": "statement_spacing", "version": VERSION,
                "compiler": COMPILER, "run_id": self.store.run_id(), "invocation_id": invocation,
                "unit_id": digest(seed.as_bytes()), "pkg_name": unit.pkg_name,
                "crate_name": unit.crate_name, "is_test": unit.is_test,
                "crate_types": unit.crate_types, "files": [path], "skipped_boundaries": 0,
                "token_hashes": {path.clone(): digest(b"tokens")},
                "file_digests": {path.clone(): digest(&data)},
                "diagnostics": [{
                    "rule": "statement_spacing_bindings", "message": "separate", "file": path,
                    "line": 2, "column": 15, "byte_start": 25, "byte_end": 30,
                    "fixable": true, "replacement": "\n\n    ",
                }],
            }));
        }

        fn plan(
            &self,
            units: &[Unit],
            fresh: &[Value],
            invocation: &str,
            full: bool,
        ) -> Result<Plan> {
            let snapshot = self.snapshot()?;
            let context = ProbeContext {
                store: &self.store,
                snapshot: &snapshot,
            };
            return plan(
                &context,
                &self.root,
                units,
                fresh,
                invocation,
                Some(COMPILER),
                full,
            );
        }

        fn commit(&self, plan: Plan) -> Result<()> {
            return self.store.commit(
                ready(plan)?
                    .1
                    .ok_or_else(|| return failure("missing update"))?,
            );
        }
    }

    fn target(crate_name: &str, kind: &str, is_test: bool, fresh: bool) -> Unit {
        let crate_types = if kind == "custom-build" {
            vec!["bin".to_owned()]
        } else {
            crate_classes([kind], is_test)
        };

        return Unit {
            package_id: "demo-id".into(),
            pkg_name: "demo".into(),
            crate_name: crate_name.replace('-', "_"),
            target_name: crate_name.into(),
            kinds: vec![kind.into()],
            crate_types,
            is_test,
            fresh,
        };
    }

    fn unit(crate_name: &str, kind: &str, fresh: bool) -> Unit {
        return target(crate_name, kind, false, fresh);
    }

    fn ready(plan: Plan) -> Result<(Vec<Value>, Option<Update>)> {
        return match plan {
            Plan::Ready { reused, update } => Ok((reused, update)),
            Plan::Stale => Err(failure("expected a usable probe plan")),
        };
    }

    fn reused_ids(reused: &[Value]) -> Vec<&str> {
        let mut ids: Vec<_> = reused
            .iter()
            .filter_map(|probe| return probe.get("unit_id").and_then(Value::as_str))
            .collect();
        ids.sort_unstable();
        return ids;
    }

    fn lint_result(fixture: &Fixture, edits: Vec<Edit>) -> LintResult {
        return LintResult {
            findings: vec![json!({"rule": "statement_spacing_bindings", "fixable": true})],
            edits,
            checked_files: vec!["src/lib.rs".into()],
            artifacts: Vec::new(),
            run_id: fixture.store.run_id(),
            skipped_boundaries: 2,
            token_hashes: BTreeMap::from([("src/lib.rs".into(), digest(b"tokens"))]),
            cacheable: true,
            pending_probes: None,
        };
    }

    fn gap_edit() -> Edit {
        return Edit {
            relative: "src/lib.rs".into(),
            start: 25,
            end: 30,
            before: b"\n    ".to_vec(),
            after: b"\n\n    ".to_vec(),
            rule: "statement_spacing_bindings".into(),
        };
    }

    fn library() -> Value {
        return json!({"version": VERSION, "compiler": COMPILER});
    }

    struct KeyFixture {
        _temporary: tempfile::TempDir,
        root: PathBuf,
        coverage: Value,
        formatter: Value,
    }

    impl KeyFixture {
        fn new() -> Result<Self> {
            let temporary = tempfile::tempdir()?;
            let root = canonical(temporary.path())?;
            fs::write(root.join("Cargo.toml"), "[workspace]\n")?;
            fs::write(root.join("Cargo.lock"), "version = 4\n")?;

            return Ok(Self {
                _temporary: temporary,
                root,
                coverage: json!({"features": []}),
                formatter: json!({"rustfmt": "1"}),
            });
        }

        fn material(
            &self,
            coverage: &Value,
            offline: bool,
            environment: &[(&str, &str)],
        ) -> Result<Material> {
            let environment = environment
                .iter()
                .map(|(name, value)| return ((*name).to_owned(), (*value).to_owned()))
                .collect();

            return Material::new(&Inputs {
                cargo: "cargo",
                library: &Library::Metadata,
                root: &self.root,
                coverage,
                formatter: &self.formatter,
                offline,
                target: None,
                environment: &environment,
            });
        }

        fn base(&self) -> Result<Material> {
            return self.material(&self.coverage, false, &[]);
        }

        fn keys(&self, material: &Material) -> Result<(Option<String>, String)> {
            return Ok((
                material.workspace_key(&self.root)?,
                material.run_key(&self.root)?,
            ));
        }
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn keys_track_inputs_and_only_workspace_key_tracks_head() -> Result<()> {
        let fixture = KeyFixture::new()?;
        let root = &fixture.root;
        let base = fixture.base()?;
        assert_eq!(
            base.workspace_key(root)?,
            fixture.base()?.workspace_key(root)?
        );
        assert_ne!(base.workspace_key(root)?, Some(base.run_key(root)?));
        assert_ne!(base.run_key(root)?, base.run_key(&root.join("replica"))?);
        assert_ne!(
            base.run_key(root)?,
            fixture
                .material(&json!({"features": ["extra"]}), false, &[])?
                .run_key(root)?
        );

        fs::write(root.join("Cargo.lock"), "version = 4\n# changed\n")?;
        assert_ne!(base.run_key(root)?, fixture.base()?.run_key(root)?);

        fs::write(root.join("dylint.toml"), "[statement_spacing]\n")?;
        assert_ne!(base.run_key(root)?, fixture.base()?.run_key(root)?);

        let before = fixture.base()?;

        fs::create_dir_all(root.join(".git"))?;
        fs::write(root.join(".git/HEAD"), format!("{}\n", digest(b"commit")))?;

        let after = fixture.base()?;
        assert_ne!(before.workspace_key(root)?, after.workspace_key(root)?);
        assert_eq!(before.run_key(root)?, after.run_key(root)?);
        return Ok(());
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn configuration_outside_sources_changes_both_keys() -> Result<()> {
        let fixture = KeyFixture::new()?;
        let base = fixture.keys(&fixture.base()?)?;
        let with = |offline: bool, environment: &[(&str, &str)]| {
            return fixture.keys(&fixture.material(&fixture.coverage, offline, environment)?);
        };
        let inline = with(
            false,
            &[("DYLINT_TOML", "[statement_spacing]\nexclude = []\n")],
        )?;
        assert_ne!(inline.0, base.0);
        assert_ne!(inline.1, base.1);
        assert_ne!(
            with(false, &[("DYLINT_TOML", "[statement_spacing]\n")])?,
            inline
        );

        let offline = with(true, &[])?;
        assert_ne!(offline.0, base.0);
        assert_ne!(offline.1, base.1);

        for name in [
            "CARGO_PROFILE_DEV_DEBUG",
            "RUSTC_WRAPPER",
            "CARGO_NET_OFFLINE",
        ] {
            assert_ne!(with(false, &[(name, "1")])?.1, base.1, "{name}");
        }

        assert_eq!(with(false, &[("HOME", "/elsewhere")])?, base);
        return Ok(());
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn workspace_key_is_withheld_when_git_state_is_unbounded() -> Result<()> {
        let fixture = KeyFixture::new()?;
        assert!(fixture.base()?.workspace_key(&fixture.root)?.is_some());

        let overridden = fixture.material(&fixture.coverage, false, &[("GIT_DIR", "/repo")])?;
        assert_eq!(overridden.workspace_key(&fixture.root)?, None);
        assert_eq!(
            overridden.run_key(&fixture.root)?,
            fixture
                .material(&fixture.coverage, false, &[("GIT_DIR", "/repo")])?
                .run_key(&fixture.root)?
        );

        // A repository whose HEAD cannot be read could be on any commit.
        fs::create_dir_all(fixture.root.join(".git"))?;
        assert!(git_head(&fixture.root).is_err());
        assert_eq!(fixture.base()?.workspace_key(&fixture.root)?, None);

        fs::write(fixture.root.join(".git/HEAD"), "ref: refs/heads/main\n")?;
        assert!(fixture.base()?.workspace_key(&fixture.root)?.is_some());

        let floating = "[workspace]\n[workspace.metadata.dylint]\nlibraries = [{ git = \"https://example.invalid/lints\" }]\n";
        fs::write(fixture.root.join("Cargo.toml"), floating)?;
        assert_eq!(fixture.base()?.workspace_key(&fixture.root)?, None);

        let pinned = floating.replace(" }]", ", rev = \"abc\" }]");
        fs::write(fixture.root.join("Cargo.toml"), pinned)?;
        assert!(fixture.base()?.workspace_key(&fixture.root)?.is_some());
        return Ok(());
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn metadata_path_libraries_are_part_of_the_key() -> Result<()> {
        let fixture = KeyFixture::new()?;
        let lints = fixture.root.join("lints");
        fs::create_dir_all(lints.join("src"))?;
        fs::write(lints.join("Cargo.toml"), "[package]\nname = \"lints\"\n")?;
        fs::write(lints.join("src/lib.rs"), "// v1\n")?;
        fs::write(
            fixture.root.join("Cargo.toml"),
            "[workspace]\n[workspace.metadata.dylint]\nlibraries = [{ path = \"lints\" }]\n",
        )?;

        let before = fixture.keys(&fixture.base()?)?;

        fs::write(lints.join("src/lib.rs"), "// v2\n")?;

        let after = fixture.keys(&fixture.base()?)?;
        assert_ne!(before.0, after.0);
        assert_ne!(before.1, after.1);
        return Ok(());
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn snapshot_fingerprint_covers_modes_sizes_and_links() -> Result<()> {
        let state = FileState {
            digest: digest(b"source"),
            mode: 0o644,
            size: 6,
            link: None,
        };
        let snapshot = Snapshot::from([("src/lib.rs".to_owned(), state.clone())]);
        let base = snapshot_fingerprint(&snapshot)?;
        let changed = |state: FileState| {
            return snapshot_fingerprint(&Snapshot::from([("src/lib.rs".to_owned(), state)]));
        };

        assert_ne!(
            changed(FileState {
                mode: 0o755,
                ..state.clone()
            })?,
            base
        );
        assert_ne!(
            changed(FileState {
                size: 7,
                ..state.clone()
            })?,
            base
        );
        assert_ne!(
            changed(FileState {
                link: Some(PathBuf::from("main.rs")),
                ..state.clone()
            })?,
            base
        );
        assert_eq!(changed(state)?, base);
        return Ok(());
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn source_digest_follows_sources_and_path_dependencies() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let base = canonical(temporary.path())?;
        let lint = base.join("lint");
        let core = base.join("core");

        for directory in [&lint, &core] {
            fs::create_dir_all(directory.join("src/nested"))?;
            fs::write(directory.join("src/nested/mod.rs"), "// v1\n")?;
        }

        fs::write(
            lint.join("Cargo.toml"),
            "[package]\nname = \"lint\"\n[dependencies]\ncore = { path = \"../core\" }\n",
        )?;

        fs::write(core.join("Cargo.toml"), "[package]\nname = \"core\"\n")?;

        let lints = [lint.clone()];
        let original = source_digest(&lints)?;

        fs::create_dir_all(lint.join("target"))?;
        fs::write(lint.join("target/output"), "build output")?;

        assert_eq!(source_digest(&lints)?, original);

        fs::write(core.join("src/nested/mod.rs"), "// v2\n")?;

        let dependency_changed = source_digest(&lints)?;
        assert_ne!(dependency_changed, original);

        fs::write(lint.join("build.rs"), "fn main() {}\n")?;

        let with_build_script = source_digest(&lints)?;
        assert_ne!(with_build_script, dependency_changed);

        // `include_str!` inputs and Cargo configuration live outside `src/`.
        fs::create_dir_all(lint.join(".cargo"))?;
        fs::write(lint.join(".cargo/config.toml"), "[build]\n")?;

        let configured = source_digest(&lints)?;
        assert_ne!(configured, with_build_script);

        fs::write(lint.join("messages.txt"), "text\n")?;

        assert_ne!(source_digest(&lints)?, configured);
        return Ok(());
    }

    #[cfg(target_os = "linux")]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn source_digest_rejects_special_files_without_blocking() -> Result<()> {
        use rustix::fs::{CWD, FileType, Mode, mknodat};

        let temporary = tempfile::tempdir()?;
        let lint = canonical(temporary.path())?;
        fs::write(lint.join("Cargo.toml"), "[package]\nname = \"lint\"\n")?;
        mknodat(
            CWD,
            lint.join("pipe"),
            FileType::Fifo,
            Mode::from_raw_mode(0o600),
            0,
        )?;
        assert!(source_digest(&[lint]).is_err());
        return Ok(());
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn git_head_resolves_refs_without_running_git() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let base = canonical(temporary.path())?;
        let workspace = base.join("repository/nested");
        fs::create_dir_all(&workspace)?;
        assert_eq!(git_head(&workspace)?, None);

        let git = base.join("repository/.git");
        fs::create_dir_all(git.join("refs/heads"))?;
        fs::write(git.join("HEAD"), "ref: refs/heads/main\n")?;

        let on_main = |oid: &str| return Some(format!("ref: refs/heads/main\n{oid}"));

        assert_eq!(git_head(&workspace)?, on_main("unborn"));

        let packed = digest(b"packed");
        fs::write(
            git.join("packed-refs"),
            format!(
                "# pack-refs with: peeled\n{packed} refs/heads/main\n^{}\n",
                digest(b"peeled")
            ),
        )?;
        assert_eq!(git_head(&workspace)?, on_main(&packed));

        let loose = digest(b"loose");
        fs::write(git.join("refs/heads/main"), format!("{loose}\n"))?;
        assert_eq!(git_head(&workspace)?, on_main(&loose));

        // Switching branches at the same commit is still a different checkout.
        fs::write(git.join("refs/heads/topic"), format!("{loose}\n"))?;
        fs::write(git.join("HEAD"), "ref: refs/heads/topic\n")?;

        assert_eq!(
            git_head(&workspace)?,
            Some(format!("ref: refs/heads/topic\n{loose}"))
        );

        fs::write(git.join("HEAD"), "ref: refs/heads/main\n")?;

        // Linked worktrees keep HEAD privately and refs in the common directory.
        let linked = base.join("linked");
        let private = git.join("worktrees/linked");

        fs::create_dir_all(&linked)?;
        fs::create_dir_all(&private)?;
        fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", private.display()),
        )?;
        fs::write(private.join("commondir"), "../..\n")?;
        fs::write(private.join("HEAD"), "ref: refs/heads/main\n")?;

        assert_eq!(git_head(&linked)?, on_main(&loose));

        let detached = digest(b"detached");
        fs::write(private.join("HEAD"), format!("{detached}\n"))?;
        assert_eq!(git_head(&linked)?, Some(detached));

        fs::remove_file(private.join("HEAD"))?;

        assert!(git_head(&linked).is_err());
        return Ok(());
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn workspace_entries_hit_only_for_the_same_key_sources_and_binary() -> Result<()> {
        let fixture = Fixture::new()?;
        let store = Store::new(&fixture.root.join("target/statement-spacing"));
        let binary = json!({"path": "/lib.so", "sha256": digest(b"library")});
        let entry = WorkspaceEntry::new(
            &lint_result(&fixture, vec![gap_edit()]),
            library(),
            Some(binary.clone()),
        );

        store.save_workspace("key", "sources", &entry)?;
        let hit = store
            .load_workspace("key", "sources", &fixture.root, Some(&binary))
            .ok_or_else(|| return failure("expected a workspace cache hit"))?
            .into_result();

        assert_eq!(hit.edits, vec![gap_edit()]);
        assert_eq!(hit.checked_files, vec!["src/lib.rs".to_owned()]);
        assert_eq!(hit.skipped_boundaries, 2);
        assert_eq!(hit.findings.len(), 1);
        assert!(
            store
                .load_workspace("key", "changed", &fixture.root, Some(&binary))
                .is_none()
        );
        assert!(
            store
                .load_workspace("other", "sources", &fixture.root, Some(&binary))
                .is_none()
        );
        assert!(
            store
                .load_workspace("key", "sources", &fixture.root, None)
                .is_none()
        );

        fs::write(store.workspace_path("key"), "{ corrupt")?;

        assert!(
            store
                .load_workspace("key", "sources", &fixture.root, Some(&binary))
                .is_none()
        );
        return Ok(());
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn tampered_workspace_edits_are_never_served() -> Result<()> {
        let fixture = Fixture::new()?;
        let store = Store::new(&fixture.root.join("target/statement-spacing"));
        let entry = WorkspaceEntry::new(&lint_result(&fixture, vec![gap_edit()]), library(), None);
        store.save_workspace("key", "sources", &entry)?;
        let saved = read_json(&store.workspace_path("key"))
            .ok_or_else(|| return failure("missing saved entry"))?;

        assert!(
            store
                .load_workspace("key", "sources", &fixture.root, None)
                .is_some()
        );

        let replaced = |changed: &Value| -> Result<bool> {
            atomic_json(&store.workspace_path("key"), changed)?;

            return Ok(store
                .load_workspace("key", "sources", &fixture.root, None)
                .is_none());
        };

        let tamper = |field: &str, value: Value| -> Result<bool> {
            let mut changed = saved.clone();
            let edit = changed
                .get_mut("edits")
                .and_then(|edits| return edits.get_mut(0))
                .ok_or_else(|| return failure("missing saved edit"))?;
            edit[field] = value;

            return replaced(&changed);
        };

        assert!(tamper("after", json!("\n    unsafe {}\n    "))?);
        assert!(tamper("before", json!("\n\n   "))?);
        assert!(tamper("start", json!(20))?);
        assert!(tamper("relative", json!("../outside.rs"))?);
        assert!(tamper("relative", json!("src/main.rs"))?);
        assert!(tamper("rule", json!("unused_variables"))?);

        let mut overlapping = saved.clone();
        if let Some(edits) = overlapping.get_mut("edits").and_then(Value::as_array_mut) {
            let mut shifted = edits.first().cloned().unwrap_or_default();
            shifted["start"] = json!(27);
            shifted["end"] = json!(27);
            shifted["before"] = json!("");
            edits.push(shifted);
        }

        assert!(replaced(&overlapping)?);

        // Checked files and their fingerprints must describe the same set.
        let mut unfingerprinted = saved.clone();
        unfingerprinted["checked_files"] = json!(["src/lib.rs", "src/main.rs"]);
        assert!(replaced(&unfingerprinted)?);

        let mut unchecked = saved.clone();
        unchecked["checked_files"] = json!([]);
        unchecked["token_hashes"] = json!({});
        unchecked["edits"] = json!([]);
        assert!(replaced(&unchecked)?);

        // The edit is checked against current bytes even when the key matches.
        atomic_json(&store.workspace_path("key"), &saved)?;

        fs::write(fixture.root.join("src/lib.rs"), b"fn one() {}\n")?;

        assert!(
            store
                .load_workspace("key", "sources", &fixture.root, None)
                .is_none()
        );
        return Ok(());
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn workspace_cache_keeps_newest_entries() -> Result<()> {
        let fixture = Fixture::new()?;
        let store = Store::new(&fixture.root.join("target/statement-spacing"));
        let entry = WorkspaceEntry::clean(&lint_result(&fixture, Vec::new()), library(), None);

        for index in 0..=KEPT_WORKSPACES {
            store.save_workspace(&format!("key{index:02}"), "sources", &entry)?;
            let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000 + index as u64);
            fs::File::options()
                .write(true)
                .open(store.workspace_path(&format!("key{index:02}")))?
                .set_modified(time)?;
        }

        store.save_workspace("latest", "sources", &entry)?;
        let remaining = fs::read_dir(store.directory.join("workspaces"))?.count();
        assert_eq!(remaining, KEPT_WORKSPACES);
        assert!(!store.workspace_path("key00").exists());
        assert!(!store.workspace_path("key01").exists());
        assert!(store.workspace_path("latest").exists());
        return Ok(());
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn aborted_or_failed_builds_are_not_cacheable() -> Result<()> {
        let fixture = Fixture::new()?;
        let lib = fixture.probe("lib", &unit("demo", "lib", false), "src/lib.rs", "now")?;
        let members = &fixture.store.members;
        let artifact = json!({
            "reason": "compiler-artifact", "package_id": "demo-id", "fresh": false,
            "target": {"name": "demo", "kind": ["lib"], "crate_types": ["lib"]},
            "profile": {"test": false},
        });

        let collect = |lines: &[Value]| -> Result<Collector<'_>> {
            let mut collector = Collector::new(&fixture.root, false, Some(members));
            let text: Vec<String> = lines.iter().map(Value::to_string).collect();
            collector.read(&text.join("\n"))?;
            return Ok(collector);
        };

        let cacheable = |code: i32, collector: &Collector<'_>| {
            return run_cacheable(
                code,
                collector.build_succeeded(),
                collector.malformed_units(),
                slice::from_ref(&lib),
            );
        };

        let finished = json!({"reason": "build-finished", "success": true});
        let complete = collect(&[artifact.clone(), finished.clone()])?;
        assert_eq!(complete.units().len(), 1);
        assert!(cacheable(0, &complete));
        assert!(!cacheable(101, &complete));

        // A deny-level finding stops Cargo before the remaining targets compile.
        let aborted = json!({"reason": "build-finished", "success": false});

        assert!(!cacheable(0, &collect(&[artifact.clone(), aborted])?));
        assert!(!cacheable(0, &collect(slice::from_ref(&artifact))?));

        let mut unnamed = artifact.clone();
        unnamed["target"]
            .as_object_mut()
            .ok_or_else(|| return failure("missing target"))?
            .remove("name");
        let malformed = collect(&[unnamed.clone(), finished.clone()])?;
        assert!(malformed.malformed_units());
        assert!(!cacheable(0, &malformed));

        // Artifacts of non-members, such as registry dependencies, carry no probe.
        let mut foreign = unnamed;
        foreign["package_id"] = json!("other-id");
        let dependency = collect(&[artifact, foreign, finished])?;
        assert!(!dependency.malformed_units());
        assert!(cacheable(0, &dependency));

        let mut inconsistent = lib.clone();
        inconsistent["file_digests"] = json!({});
        assert!(!run_cacheable(0, true, false, &[inconsistent]));
        assert!(!run_cacheable(0, true, false, &[]));
        return Ok(());
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn skipped_units_reuse_verified_probes() -> Result<()> {
        let fixture = Fixture::new()?;
        let rebuilt = [unit("demo", "lib", false)];
        let lib = fixture.probe("lib", &rebuilt[0], "src/lib.rs", "first")?;
        let (reused, update) =
            ready(fixture.plan(&rebuilt, slice::from_ref(&lib), "first", true)?)?;
        assert!(reused.is_empty());

        fixture
            .store
            .commit(update.ok_or_else(|| return failure("missing update"))?)?;

        let units = [unit("demo", "lib", true)];
        let (reused, update) = ready(fixture.plan(&units, &[], "second", true)?)?;
        assert_eq!(reused, vec![lib]);

        fixture
            .store
            .commit(update.ok_or_else(|| return failure("missing update"))?)?;

        assert_eq!(
            reused_ids(&ready(fixture.plan(&units, &[], "third", true)?)?.0).len(),
            1
        );
        return Ok(());
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn unverifiable_cached_probes_force_a_fresh_run() -> Result<()> {
        let fixture = Fixture::new()?;
        let units = [unit("demo", "lib", true)];
        assert!(matches!(
            fixture.plan(&units, &[], "next", true)?,
            Plan::Stale
        ));

        let rebuilt = unit("demo", "lib", false);
        let lib = fixture.probe("lib", &rebuilt, "src/lib.rs", "first")?;
        fixture.commit(fixture.plan(
            slice::from_ref(&rebuilt),
            slice::from_ref(&lib),
            "first",
            true,
        )?)?;
        let path = fixture
            .store
            .directory
            .join(format!("{}.json", digest(b"lib")));

        let stale_with = |probe: &Value| -> Result<bool> {
            atomic_json(&path, probe)?;

            let stale = matches!(fixture.plan(&units, &[], "next", true)?, Plan::Stale);
            atomic_json(&path, &lib)?;
            return Ok(stale);
        };

        let changed = |field: &str, value: Value| {
            let mut probe = lib.clone();
            probe[field] = value;
            return probe;
        };

        assert!(!stale_with(&lib)?);
        assert!(stale_with(&changed("run_id", json!("other")))?);
        assert!(stale_with(&changed(
            "compiler",
            json!("rustc 2.0.0\ncommit-hash: other\n")
        ))?);
        assert!(stale_with(&changed("unit_id", json!(digest(b"other"))))?);
        assert!(stale_with(&changed("crate_name", json!("other")))?);
        assert!(stale_with(&changed("crate_types", json!(["bin"])))?);
        assert!(stale_with(&changed("crate_types", json!([])))?);
        assert!(stale_with(&changed(
            "diagnostics",
            json!([{"rule": "statement_spacing_bindings"}])
        ))?);
        assert!(stale_with(&changed("file_digests", json!({})))?);
        assert!(stale_with(&changed(
            "token_hashes",
            json!({fixture.path("src/main.rs"): digest(b"tokens")})
        ))?);
        assert!(stale_with(&changed(
            "files",
            json!([fixture.path("src/lib.rs"), fixture.path("src/lib.rs")])
        ))?);

        fs::write(fixture.root.join("src/lib.rs"), b"fn changed() {}\n")?;

        assert!(matches!(
            fixture.plan(&units, &[], "next", true)?,
            Plan::Stale
        ));
        return Ok(());
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn rebuilt_units_must_report_probes_from_this_invocation() -> Result<()> {
        let fixture = Fixture::new()?;
        let units = [unit("demo", "lib", false)];
        let missing = fixture.plan(&units, &[], "now", true);
        assert!(missing.is_err_and(|error| return error.to_string().contains("did not report")));

        let earlier = fixture.probe("lib", &units[0], "src/lib.rs", "earlier")?;
        let replayed = fixture.plan(&units, &[earlier], "now", true);
        assert!(replayed.is_err_and(|error| return error.to_string().contains("run nonce")));

        // A probe that no reported unit accounts for means Cargo's list is incomplete.
        let stray = fixture.probe("bin", &unit("demo", "bin", false), "src/main.rs", "now")?;
        assert!(matches!(
            fixture.plan(&[], &[stray], "now", true)?,
            Plan::Stale
        ));

        // Build scripts may legitimately run without a statement_spacing probe.
        let script = [unit("build-script-build", "custom-build", false)];
        fixture.commit(fixture.plan(&script, &[], "now", true)?)?;

        let script = [unit("build-script-build", "custom-build", true)];
        assert!(
            ready(fixture.plan(&script, &[], "later", true)?)?
                .0
                .is_empty()
        );
        return Ok(());
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn legacy_probes_are_only_accepted_when_cargo_reran_everything() -> Result<()> {
        let fixture = Fixture::new()?;
        let mut legacy = fixture.probe("lib", &unit("demo", "lib", false), "src/lib.rs", "now")?;
        if let Some(map) = legacy.as_object_mut() {
            map.remove("unit_id");
        }

        let (reused, update) = ready(fixture.plan(
            &[unit("demo", "lib", false)],
            &[legacy.clone()],
            "now",
            true,
        )?)?;
        assert!(reused.is_empty() && update.is_none());
        assert!(matches!(
            fixture.plan(&[unit("demo", "lib", true)], &[legacy], "now", true)?,
            Plan::Stale
        ));
        return Ok(());
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn same_named_lib_and_bin_never_share_probes() -> Result<()> {
        let fixture = Fixture::new()?;
        let rebuilt = [unit("demo", "lib", false), unit("demo", "bin", false)];
        let lib = fixture.probe("lib", &rebuilt[0], "src/lib.rs", "first")?;
        let bin = fixture.probe("bin", &rebuilt[1], "src/main.rs", "first")?;
        fixture.commit(fixture.plan(&rebuilt, &[lib, bin], "first", true)?)?;

        // A rebuilt library with a new unit id leaves the binary's probe alone.
        let mixed = [unit("demo", "lib", false), unit("demo", "bin", true)];
        let renamed = fixture.probe("lib-v2", &mixed[0], "src/lib.rs", "second")?;
        let (reused, _) = ready(fixture.plan(&mixed, &[renamed], "second", true)?)?;
        assert_eq!(reused_ids(&reused), vec![digest(b"bin").as_str()]);
        return Ok(());
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn same_named_test_harnesses_reuse_only_the_skipped_sibling() -> Result<()> {
        let fixture = Fixture::new()?;
        let rebuilt = [
            target("demo", "lib", true, false),
            target("demo", "bin", true, false),
        ];
        let lib = fixture.probe("lib", &rebuilt[0], "src/lib.rs", "first")?;
        let bin = fixture.probe("bin", &rebuilt[1], "src/main.rs", "first")?;
        fixture.commit(fixture.plan(&rebuilt, &[lib.clone(), bin], "first", true)?)?;

        let mixed = [
            target("demo", "lib", true, false),
            target("demo", "bin", true, true),
        ];
        let relinted = fixture.probe("lib", &mixed[0], "src/lib.rs", "second")?;
        let (reused, _) = ready(fixture.plan(&mixed, &[relinted], "second", true)?)?;
        assert_eq!(reused_ids(&reused), vec![digest(b"bin").as_str()]);

        // A rebuilt sibling with a new unit id leaves two candidates for one skipped unit.
        let renamed = fixture.probe("lib-v2", &mixed[0], "src/lib.rs", "third")?;
        assert!(matches!(
            fixture.plan(&mixed, &[renamed], "third", true)?,
            Plan::Stale
        ));

        let changed_targets = [target("demo", "lib", true, true)];
        assert!(matches!(
            fixture.plan(&changed_targets, &[], "fourth", true)?,
            Plan::Stale
        ));

        drop(lib);
        return Ok(());
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn harness_false_bench_matches_cargo_test_profile() -> Result<()> {
        let fixture = Fixture::new()?;
        let rebuilt = [target("compiler", "bench", true, false)];
        let mut bench = fixture.probe("bench", &rebuilt[0], "src/main.rs", "first")?;
        bench["is_test"] = json!(false);
        fixture.commit(fixture.plan(&rebuilt, slice::from_ref(&bench), "first", true)?)?;

        let skipped = [target("compiler", "bench", true, true)];
        let (reused, _) = ready(fixture.plan(&skipped, &[], "second", true)?)?;
        assert_eq!(reused, vec![bench]);
        return Ok(());
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn fully_skipped_group_needs_one_probe_per_unit() -> Result<()> {
        let fixture = Fixture::new()?;
        let rebuilt = [
            target("demo", "lib", true, false),
            target("demo", "bin", true, false),
        ];
        let lib = fixture.probe("lib", &rebuilt[0], "src/lib.rs", "first")?;
        let bin = fixture.probe("bin", &rebuilt[1], "src/main.rs", "first")?;
        fixture.commit(fixture.plan(&rebuilt, &[lib, bin], "first", true)?)?;

        let skipped = [
            target("demo", "lib", true, true),
            target("demo", "bin", true, true),
        ];
        assert_eq!(
            reused_ids(&ready(fixture.plan(&skipped, &[], "second", true)?)?.0).len(),
            2
        );

        // Drop one probe from the index: two skipped units, one cached probe.
        let path = fixture.store.directory.join(INDEX);
        let mut index = read_json(&path).ok_or_else(|| return failure("missing index"))?;
        for entry in index["units"]
            .as_object_mut()
            .ok_or_else(|| return failure("missing units"))?
            .values_mut()
        {
            if let Some(probes) = entry["probes"].as_array_mut() {
                probes.retain(|id| return id != &json!(digest(b"bin")));
            }
        }

        atomic_json(&path, &index)?;

        assert!(matches!(
            fixture.plan(&skipped, &[], "third", true)?,
            Plan::Stale
        ));
        return Ok(());
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn full_runs_drop_vanished_units_and_partial_runs_keep_them() -> Result<()> {
        let fixture = Fixture::new()?;
        let both = [unit("demo", "lib", false), unit("demo-bin", "bin", false)];
        let lib = fixture.probe("lib", &both[0], "src/lib.rs", "first")?;
        let bin = fixture.probe("bin", &both[1], "src/main.rs", "first")?;
        fixture.commit(fixture.plan(&both, &[lib, bin], "first", true)?)?;
        let bin_path = fixture
            .store
            .directory
            .join(format!("{}.json", digest(b"bin")));

        let only_lib = [unit("demo", "lib", false)];
        let lib = fixture.probe("lib", &only_lib[0], "src/lib.rs", "partial")?;
        fixture.commit(fixture.plan(&only_lib, &[lib], "partial", false)?)?;

        assert!(bin_path.exists());

        let lib = fixture.probe("lib", &only_lib[0], "src/lib.rs", "full")?;
        fixture.commit(fixture.plan(&only_lib, &[lib], "full", true)?)?;

        assert!(!bin_path.exists());
        assert!(matches!(
            fixture.plan(&[unit("demo-bin", "bin", true)], &[], "later", true)?,
            Plan::Stale
        ));
        return Ok(());
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn advancing_the_generation_discards_probes_and_survives_reopening() -> Result<()> {
        let fixture = Fixture::new()?;
        let rebuilt = unit("demo", "lib", false);
        let lib = fixture.probe("lib", &rebuilt, "src/lib.rs", "first")?;
        fixture.commit(fixture.plan(
            slice::from_ref(&rebuilt),
            slice::from_ref(&lib),
            "first",
            true,
        )?)?;
        let first = fixture.store.run_id();
        fixture.store.advance()?;
        let second = fixture.store.run_id();
        assert_ne!(first, second);
        assert!(matches!(
            fixture.plan(&[unit("demo", "lib", true)], &[], "second", true)?,
            Plan::Stale
        ));

        // The retry under the new generation seeds probes for the next pass.
        let relinted = fixture.probe("lib", &rebuilt, "src/lib.rs", "retry")?;
        fixture.commit(fixture.plan(
            slice::from_ref(&rebuilt),
            slice::from_ref(&relinted),
            "retry",
            true,
        )?)?;

        let metadata = json!({
            "workspace_members": ["demo-id"],
            "packages": [{"id": "demo-id", "name": "demo"}],
        });
        let reopened = Store::new(&fixture.root.join("target/statement-spacing"))
            .probes(fixture.store.run_key.clone(), &metadata);
        assert_eq!(reopened.run_id(), second);
        assert_eq!(
            reused_ids(&ready(fixture.plan(&[unit("demo", "lib", true)], &[], "third", true)?)?.0),
            vec![digest(b"lib").as_str()]
        );
        return Ok(());
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn probe_stores_keep_the_newest_runs() -> Result<()> {
        let fixture = Fixture::new()?;
        let runs = fixture
            .store
            .directory
            .parent()
            .ok_or_else(|| return failure("missing probe root"))?
            .to_path_buf();

        for index in 0..KEPT_RUNS + 2 {
            let directory = runs.join(format!("old{index}"));
            fs::create_dir_all(&directory)?;

            let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000 + index as u64);
            set_directory_modified(&directory, time)?;
        }

        let rebuilt = unit("demo", "lib", false);
        let lib = fixture.probe("lib", &rebuilt, "src/lib.rs", "now")?;
        fixture.commit(fixture.plan(slice::from_ref(&rebuilt), &[lib], "now", true)?)?;

        assert_eq!(fs::read_dir(&runs)?.count(), KEPT_RUNS);
        assert!(fixture.store.directory.join(INDEX).exists());
        assert!(!runs.join("old0").exists());
        return Ok(());
    }
}
