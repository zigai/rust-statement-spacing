use crate::cache::Update;
use crate::workspace::{assert_no_symlink, relative_path, safe_relative};
use crate::{Result, VERSION, failure};
use serde_json::{Value, json};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, hash_map::Entry};
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) const MAX_JSON_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Edit {
    pub(crate) relative: String,
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) before: Vec<u8>,
    pub(crate) after: Vec<u8>,
    pub(crate) rule: String,
}

pub(crate) struct LintResult {
    pub(crate) findings: Vec<Value>,
    pub(crate) edits: Vec<Edit>,
    pub(crate) checked_files: Vec<String>,
    pub(crate) artifacts: Vec<Value>,
    pub(crate) run_id: String,
    pub(crate) skipped_boundaries: u64,
    pub(crate) token_hashes: BTreeMap<String, String>,
    pub(crate) cacheable: bool,
    /// Probe-cache update, published only after the caller re-verifies the sources.
    pub(crate) pending_probes: Option<Update>,
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct FindingKey {
    file: Option<String>,
    start: Option<u64>,
    end: Option<u64>,
    line: Option<u64>,
    column: Option<u64>,
    rule: String,
    message: String,
}

pub(crate) fn spacing_rule(rule: &str) -> bool {
    return matches!(
        rule.strip_prefix("statement_spacing_"),
        Some(
            "bindings"
                | "expressions"
                | "control_flow"
                | "after_block"
                | "exit"
                | "result_check"
                | "item_spacing"
                | "layout"
        )
    );
}

fn suggestions<'doc>(node: &'doc Value, proposals: &mut Vec<&'doc Value>) {
    if let Some(spans) = node.get("spans").and_then(Value::as_array) {
        for span in spans {
            if span
                .get("suggested_replacement")
                .is_some_and(|replacement| return !replacement.is_null())
                && span.get("suggestion_applicability").and_then(Value::as_str)
                    == Some("MachineApplicable")
            {
                proposals.push(span);
            }
        }
    }

    if let Some(children) = node.get("children").and_then(Value::as_array) {
        for child in children {
            suggestions(child, proposals);
        }
    }
}

fn resolve_name<'cache>(
    root: &Path,
    paths: &'cache mut HashMap<String, (PathBuf, String)>,
    name: &str,
) -> Result<&'cache (PathBuf, String)> {
    // Diagnostic file names are relative to the workspace root, not the package ID.
    return Ok(match paths.entry(name.to_owned()) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => entry.insert(relative_path(root, Path::new(name))?),
    });
}

pub(crate) struct Diagnostics {
    pub(crate) findings: Vec<Value>,
    pub(crate) edits: Vec<Edit>,
    pub(crate) artifacts: Vec<Value>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Unit {
    pub(crate) package_id: String,
    pub(crate) pkg_name: String,
    pub(crate) crate_name: String,
    pub(crate) target_name: String,
    pub(crate) kinds: Vec<String>,
    pub(crate) crate_types: Vec<String>,
    pub(crate) is_test: bool,
    pub(crate) fresh: bool,
}

/// Collapses Cargo crate types to the classes rustc reports to the lint:
/// test harnesses always build an executable, whatever the target kind.
pub(crate) fn crate_classes<'kind>(
    crate_types: impl IntoIterator<Item = &'kind str>,
    is_test: bool,
) -> Vec<String> {
    if is_test {
        return vec!["bin".to_owned()];
    }

    let mut classes: Vec<String> = crate_types
        .into_iter()
        .map(|crate_type| {
            return match crate_type {
                "bin" | "proc-macro" => crate_type,
                "lib" | "rlib" | "dylib" | "cdylib" | "staticlib" | "sdylib" => "lib",
                other => other,
            }
            .to_owned();
        })
        .collect();
    classes.sort_unstable();
    classes.dedup();
    return classes;
}

impl Unit {
    pub(crate) fn custom_build(&self) -> bool {
        return self.kinds.iter().any(|kind| return kind == "custom-build");
    }

    fn parse(event: &Value, pkg_name: &str) -> Option<Self> {
        let package_id = event.get("package_id")?.as_str()?;
        let target = event.get("target")?;
        let target_name = target.get("name")?.as_str()?;
        let strings = |field: &str| {
            return target
                .get(field)?
                .as_array()?
                .iter()
                .map(|kind| return kind.as_str())
                .collect::<Option<Vec<_>>>();
        };

        let is_test = event.get("profile")?.get("test")?.as_bool()?;
        let kinds = strings("kind")?;
        let crate_types = crate_classes(strings("crate_types")?, is_test);

        if kinds.is_empty() || crate_types.is_empty() {
            return None;
        }
        return Some(Self {
            package_id: package_id.to_owned(),
            pkg_name: pkg_name.to_owned(),
            crate_name: target_name.replace('-', "_"),
            target_name: target_name.to_owned(),
            kinds: kinds.into_iter().map(str::to_owned).collect(),
            crate_types,
            is_test,
            fresh: event.get("fresh")?.as_bool()?,
        });
    }
}

type LocationKey = (Option<String>, Option<u64>, Option<u64>, String, String);

pub(crate) struct Collector<'run> {
    root: &'run Path,
    retain_artifacts: bool,
    members: Option<&'run BTreeMap<String, String>>,
    findings: BTreeMap<FindingKey, Value>,
    locations: HashMap<LocationKey, (Option<u64>, Option<u64>)>,
    edits: BTreeMap<(String, usize, usize), Edit>,
    errors: Vec<String>,
    artifacts: Vec<Value>,
    units: Vec<Unit>,
    malformed_units: bool,
    build_finished: Option<bool>,
    resolved_paths: HashMap<String, (PathBuf, String)>,
    file_contents: HashMap<String, Vec<u8>>,
}

impl<'run> Collector<'run> {
    pub(crate) fn new(
        root: &'run Path,
        retain_artifacts: bool,
        members: Option<&'run BTreeMap<String, String>>,
    ) -> Self {
        return Self {
            root,
            retain_artifacts,
            members,
            findings: BTreeMap::new(),
            locations: HashMap::new(),
            edits: BTreeMap::new(),
            errors: Vec::new(),
            artifacts: Vec::new(),
            units: Vec::new(),
            malformed_units: false,
            build_finished: None,
            resolved_paths: HashMap::new(),
            file_contents: HashMap::new(),
        };
    }

    pub(crate) fn errors(&self) -> &[String] {
        return &self.errors;
    }

    pub(crate) fn units(&self) -> &[Unit] {
        return &self.units;
    }

    /// True when a workspace member's artifact lacked the fields that identify
    /// its unit, so the unit list cannot account for every compiled target.
    pub(crate) fn malformed_units(&self) -> bool {
        return self.malformed_units;
    }

    /// True only when Cargo reported that the whole build finished successfully.
    pub(crate) fn build_succeeded(&self) -> bool {
        return self.build_finished == Some(true);
    }

    pub(crate) fn read(&mut self, lines: &str) -> Result<()> {
        if lines.len() as u64 > MAX_JSON_BYTES {
            return Err(failure("Cargo JSON output exceeds the verification limit"));
        }

        for line in lines.lines() {
            if !line.trim_start().starts_with('{') {
                continue;
            }

            let Ok(event) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let reason = event.get("reason").and_then(Value::as_str);

            if reason == Some("build-finished") {
                let success = event.get("success").and_then(Value::as_bool) == Some(true);
                self.build_finished = Some(self.build_finished.unwrap_or(true) && success);

                continue;
            }

            if reason == Some("compiler-artifact") {
                if let Some(members) = self.members {
                    let member = event
                        .get("package_id")
                        .and_then(Value::as_str)
                        .map(|id| return members.get(id));
                    match member {
                        Some(None) => {}
                        Some(Some(pkg_name)) => {
                            if let Some(unit) = Unit::parse(&event, pkg_name) {
                                self.units.push(unit);
                            } else {
                                self.malformed_units = true;
                            }
                        }
                        None => self.malformed_units = true,
                    }
                }

                if self.retain_artifacts {
                    self.artifacts.push(event);
                }

                continue;
            }

            let diagnostic = if reason == Some("compiler-message")
                && event.get("message").is_some_and(Value::is_object)
            {
                let Some(message) = event.get("message") else {
                    continue;
                };
                message
            } else if event.get("$message_type").and_then(Value::as_str) == Some("diagnostic") {
                &event
            } else {
                continue;
            };
            self.diagnostic(diagnostic, false)?;
        }

        return Ok(());
    }

    pub(crate) fn replay(&mut self, diagnostic: &Value) -> Result<()> {
        let event = replay_event(diagnostic)
            .ok_or_else(|| return failure("invalid cached statement_spacing diagnostic"))?;

        return self.diagnostic(&event, true);
    }

    fn diagnostic(&mut self, diagnostic: &Value, replayed: bool) -> Result<()> {
        let rule = diagnostic
            .get("code")
            .and_then(|code| return code.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !spacing_rule(rule) {
            if matches!(
                diagnostic.get("level").and_then(Value::as_str),
                Some("error" | "failure-note")
            ) {
                let message = diagnostic
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("compiler error");

                if !message.starts_with("aborting due to")
                    && !message.starts_with("For more information")
                {
                    self.errors.push(message.to_owned());
                }
            }

            return Ok(());
        }

        let mut proposals = Vec::new();
        suggestions(diagnostic, &mut proposals);

        let primary = diagnostic
            .get("spans")
            .and_then(Value::as_array)
            .and_then(|spans| {
                return spans.iter().find(|span| {
                    return span.get("is_primary").and_then(Value::as_bool) == Some(true);
                });
            });

        let mut file = primary
            .and_then(|span| return span.get("file_name"))
            .cloned()
            .unwrap_or(Value::Null);

        if let Some(name) = file.as_str().filter(|name| return !name.is_empty()) {
            file = Value::String(
                resolve_name(self.root, &mut self.resolved_paths, name)?
                    .1
                    .clone(),
            );
        }

        let position = |field| {
            return primary
                .and_then(|span| return span.get(field))
                .and_then(Value::as_u64);
        };

        let message = diagnostic
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();

        let location: LocationKey = (
            file.as_str().map(str::to_owned),
            position("byte_start"),
            position("byte_end"),
            rule.to_owned(),
            message.clone(),
        );

        let (mut line, mut column) = (position("line_start"), position("column_start"));

        if replayed {
            // Cargo may also replay its cached copy of this unit's messages;
            // merge with it even if line/column bookkeeping differs.
            if let Some(&(known_line, known_column)) = self.locations.get(&location) {
                (line, column) = (known_line, known_column);
            }
        } else {
            self.locations.entry(location).or_insert((line, column));
        }

        let key = FindingKey {
            file: file.as_str().map(str::to_owned),
            start: position("byte_start"),
            end: position("byte_end"),
            line,
            column,
            rule: rule.to_owned(),
            message,
        };

        let finding = json!({
            "rule": rule,
            "message": key.message,
            "file": file,
            "line": key.line,
            "column": key.column,
            "byte_start": key.start,
            "byte_end": key.end,
            "fixable": proposals.len() == 1
        });
        self.findings
            .entry(key)
            .and_modify(|previous| {
                // A target without an unambiguous fix must still block fixing.
                previous["fixable"] = json!(previous["fixable"] == true && proposals.len() == 1);
            })
            .or_insert(finding);

        // Always validate every target's proposals, including duplicate
        // diagnostics, so deduplication cannot hide conflicting replacements.
        if proposals.len() != 1 {
            return Ok(());
        }

        let Some(&proposal) = proposals.first() else {
            return Ok(());
        };
        let name = proposal
            .get("file_name")
            .and_then(Value::as_str)
            .ok_or_else(|| return failure("invalid suggestion file name"))?;
        let (path, relative) = resolve_name(self.root, &mut self.resolved_paths, name)?;
        if !relative.ends_with(".rs") {
            return Err(failure(format!(
                "a statement_spacing suggestion targeted a non-Rust file: {relative}"
            )));
        }

        let data = match self.file_contents.entry(relative.clone()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                assert_no_symlink(self.root, path)?;

                entry.insert(fs::read(path)?)
            }
        };

        let range = proposal
            .get("byte_start")
            .and_then(Value::as_u64)
            .zip(proposal.get("byte_end").and_then(Value::as_u64))
            .and_then(|(start, end)| {
                return Some((usize::try_from(start).ok()?, usize::try_from(end).ok()?));
            });

        let (start, end) = range
            .filter(|&(start, end)| return start <= end && end <= data.len())
            .ok_or_else(|| {
                return failure(format!("invalid suggestion byte range in {relative}"));
            })?;

        let Some(slice) = data.get(start..end) else {
            return Err(failure(format!(
                "invalid suggestion byte range in {relative}"
            )));
        };
        let before = slice.to_vec();
        let after = proposal
            .get("suggested_replacement")
            .and_then(Value::as_str)
            .ok_or_else(|| return failure("invalid suggestion replacement"))?
            .as_bytes()
            .to_vec();

        if !whitespace(&before) || !whitespace(&after) {
            return Err(failure(format!(
                "non-whitespace suggestion was rejected in {relative}"
            )));
        }

        let key = (relative.clone(), start, end);
        if let Some(previous) = self.edits.get(&key)
            && (previous.before != before || previous.after != after)
        {
            return Err(failure(format!(
                "conflicting target-specific suggestions in {relative}"
            )));
        }

        self.edits.insert(
            key,
            Edit {
                relative: relative.clone(),
                start,
                end,
                before,
                after,
                rule: rule.to_owned(),
            },
        );
        return Ok(());
    }

    pub(crate) fn finish(self) -> Result<Diagnostics> {
        let ordered: Vec<_> = self.edits.into_values().collect();
        check_overlaps(&ordered)?;

        return Ok(Diagnostics {
            findings: self.findings.into_values().collect(),
            edits: ordered,
            artifacts: self.artifacts,
        });
    }
}

pub(crate) fn whitespace(bytes: &[u8]) -> bool {
    return bytes
        .iter()
        .all(|byte| return matches!(byte, b' ' | b'\t' | b'\r' | b'\n'));
}

pub(crate) fn check_overlaps(ordered: &[Edit]) -> Result<()> {
    for pair in ordered.windows(2) {
        let [previous, current] = pair else {
            continue;
        };
        if previous.relative == current.relative
            && (previous.end > current.start || previous.start == current.start)
        {
            return Err(failure(format!(
                "overlapping suggestions in {}",
                current.relative
            )));
        }
    }

    return Ok(());
}

pub(crate) fn replay_event(diagnostic: &Value) -> Option<Value> {
    let text = |field: &str| return diagnostic.get(field)?.as_str();
    let number = |field: &str| return diagnostic.get(field)?.as_u64();
    let rule = text("rule").filter(|rule| return spacing_rule(rule))?;
    let file = text("file").filter(|file| return !file.is_empty())?;
    let (start, end) = (number("byte_start")?, number("byte_end")?);
    let fixable = diagnostic.get("fixable")?.as_bool()?;
    let replacement = diagnostic.get("replacement")?;
    let valid = if fixable {
        replacement.is_string()
    } else {
        replacement.is_null()
    };

    if !valid {
        return None;
    }

    let children = if fixable {
        json!([{"spans": [{
            "file_name": file, "byte_start": start, "byte_end": end, "is_primary": false,
            "suggested_replacement": replacement,
            "suggestion_applicability": "MachineApplicable",
        }]}])
    } else {
        json!([])
    };

    return Some(json!({
        "code": {"code": rule},
        "level": "warning",
        "message": text("message")?,
        "spans": [{
            "file_name": file, "byte_start": start, "byte_end": end, "is_primary": true,
            "line_start": number("line")?, "column_start": number("column")?,
        }],
        "children": children,
    }));
}

pub(crate) fn handshake_identity(data: &Value, run_id: &str) -> bool {
    return data.get("schema").and_then(Value::as_i64) == Some(1)
        && data.get("library").and_then(Value::as_str) == Some("statement_spacing")
        && data.get("version").and_then(Value::as_str) == Some(VERSION)
        && data.get("run_id").and_then(Value::as_str) == Some(run_id);
}

pub(crate) fn handshake_compiler(data: &Value) -> Option<&str> {
    return data
        .get("compiler")
        .and_then(Value::as_str)
        .filter(|value| {
            return value.starts_with("rustc ") && value.contains("commit-hash:");
        });
}

pub(crate) fn apply(root: &Path, edits: &[Edit]) -> Result<()> {
    let mut grouped = BTreeMap::<&str, Vec<&Edit>>::new();
    for edit in edits {
        grouped.entry(&edit.relative).or_default().push(edit);
    }

    for (name, mut group) in grouped {
        let path = root.join(safe_relative(name)?);
        assert_no_symlink(root, &path)?;
        let mut data = fs::read(&path)?;
        group.sort_by_key(|edit| return Reverse(edit.start));
        for edit in group {
            if data.get(edit.start..edit.end) != Some(edit.before.as_slice()) {
                return Err(failure(format!("stale suggestion in {name}")));
            }

            data.splice(edit.start..edit.end, edit.after.iter().copied());
        }

        fs::write(path, data)?;
    }

    return Ok(());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::canonical;

    const SOURCE: &[u8] = b"fn one() {\n    let a = 1;\n    run(a);\n}\n";

    fn cached(root: &Path, replacement: Value) -> Value {
        return json!({
            "rule": "statement_spacing_bindings", "message": "separate",
            "file": root.join("src/lib.rs"), "line": 2, "column": 15,
            "byte_start": 25, "byte_end": 30,
            "fixable": !replacement.is_null(), "replacement": replacement,
        });
    }

    fn fixture() -> Result<(tempfile::TempDir, PathBuf)> {
        let temporary = tempfile::tempdir()?;
        let root = canonical(temporary.path())?;
        fs::create_dir_all(root.join("src"))?;
        fs::write(root.join("src/lib.rs"), SOURCE)?;
        return Ok((temporary, root));
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn replayed_probe_merges_with_cargo_replayed_message() -> Result<()> {
        let (_temporary, root) = fixture()?;
        let mut cargo = replay_event(&cached(&root, json!("\n\n    ")))
            .ok_or_else(|| return failure("valid cached diagnostic"))?;
        cargo["spans"][0]["file_name"] = json!("src/lib.rs");
        cargo["spans"][0]["column_start"] = json!(14);
        let line = json!({"reason": "compiler-message", "message": cargo}).to_string();
        let mut collector = Collector::new(&root, false, None);
        collector.read(&line)?;
        collector.replay(&cached(&root, json!("\n\n    ")))?;
        let diagnostics = collector.finish()?;
        assert_eq!(diagnostics.findings.len(), 1);
        assert_eq!(
            diagnostics.edits,
            vec![Edit {
                relative: "src/lib.rs".into(),
                start: 25,
                end: 30,
                before: b"\n    ".to_vec(),
                after: b"\n\n    ".to_vec(),
                rule: "statement_spacing_bindings".into(),
            }]
        );
        return Ok(());
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn replayed_probes_follow_suggestion_rules() -> Result<()> {
        let (_temporary, root) = fixture()?;
        let mut collector = Collector::new(&root, false, None);
        assert!(
            collector
                .replay(&cached(&root, json!("\n    x\n    ")))
                .is_err()
        );
        let mut collector = Collector::new(&root, false, None);
        collector.replay(&cached(&root, Value::Null))?;
        let diagnostics = collector.finish()?;
        assert!(diagnostics.edits.is_empty());
        assert_eq!(
            diagnostics
                .findings
                .first()
                .and_then(|finding| return finding.get("fixable")),
            Some(&json!(false))
        );

        let mut missing = cached(&root, json!("\n\n    "));
        missing["replacement"] = Value::Null;
        assert!(replay_event(&missing).is_none());

        missing["rule"] = json!("unused_variables");
        missing["fixable"] = json!(false);
        assert!(replay_event(&missing).is_none());
        return Ok(());
    }
}
