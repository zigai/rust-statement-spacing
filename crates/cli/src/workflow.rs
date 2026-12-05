use crate::{
    Options, Result, VERSION, baseline, cache, cargo, diff, failure, protocol, replica, report,
    transaction, workspace,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::str;

pub(crate) struct Driver {
    pub(crate) options: Options,
    pub(crate) report: Value,
    pub(crate) toolchain: Option<String>,
    pub(crate) library: Option<cargo::Library>,
}

impl Driver {
    pub(crate) fn new(options: Options) -> Self {
        let report = json!({
            "schema": 1, "version": VERSION, "mode": options.command,
            "status": "running", "commands": [], "changed_files": [],
        });

        let toolchain = options.format_toolchain.clone();

        return Self {
            options,
            report,
            toolchain,
            library: None,
        };
    }

    pub(crate) fn set_report(&mut self, key: &str, value: Value) {
        if let Some(map) = self.report.as_object_mut() {
            map.insert(key.into(), value);
        }
    }

    // A cache is only an accelerator: once sources are verified or committed,
    // failing to store a result must not turn the run into a failure.
    fn best_effort(&mut self, outcome: Result<()>) {
        if let Err(error) = outcome {
            self.set_report("cache_error", error.to_string().into());
        }
    }

    pub(crate) fn execute(&mut self) -> Result<u8> {
        cargo::setup_cancellation()?;

        let limit = self.options.max_snapshot_mib * 1024 * 1024;
        let exclusions = self
            .options
            .snapshot_exclude
            .iter()
            .map(|name| return workspace::safe_relative(name))
            .collect::<Result<Vec<_>>>()?;
        self.set_report("snapshot_exclusions", json!(exclusions));
        let root = self.locate()?;
        let _lock = transaction::workspace_lock(&root)?;
        if self.options.command == "recover" {
            self.set_report(
                "recovered_transactions",
                json!(transaction::recover(&root)?),
            );
            self.set_report("status", "recovered".into());

            return Ok(0);
        }

        let unfinished = root.join(".statement-spacing/transactions");

        if unfinished.exists() && fs::read_dir(&unfinished)?.next().transpose()?.is_some() {
            return Err(failure(
                "unfinished transaction found; run cargo statement-spacing recover first",
            ));
        }

        workspace::reject_ancestor_config(&root)?;
        let gitignores = workspace::GitIgnoreStack::external(&root)?;
        let original = workspace::scan(&root, limit, &exclusions, &gitignores, true)?;

        if !root.join("Cargo.lock").is_file() {
            return Err(failure(
                "verified mode requires Cargo.lock; run cargo generate-lockfile first",
            ));
        }

        let identity = self.identity(&root)?;
        self.set_report("formatter", identity.clone());
        self.set_report("source_fingerprint", source_fingerprint(&original)?.into());

        let fingerprint = cache::snapshot_fingerprint(&original)?;

        if !self.options.format_first {
            self.fmt(&root, false)?;
        }

        let temporary = tempfile::Builder::new()
            .prefix("statement-spacing-")
            .tempdir()?;
        let check = self.options.command == "check";
        let coverage = self.coverage(&exclusions);
        self.set_report("coverage", coverage.clone());
        let root_metadata = self.metadata(&root, check)?;
        let target = cargo::lint_target(&root_metadata)?;
        let library = self.resolve_library(&root)?;
        self.library = Some(library.clone());

        // Build scripts can observe the checkout path, so a replica's result
        // does not describe the project itself.
        let path_sensitive = has_build_scripts(&root_metadata);

        let caching = if self.options.no_cache {
            None
        } else {
            let environment = cache::process_environment();
            let inputs = cache::Inputs {
                cargo: &self.options.cargo,
                library: &library,
                root: &root,
                coverage: &coverage,
                formatter: &identity,
                offline: self.options.offline,
                target: self.options.target.as_deref(),
                environment: &environment,
            };

            match cache::Material::new(&inputs) {
                Ok(material) => Some(Caching {
                    store: cache::Store::new(&target),
                    workspace_key: material.workspace_key(&root)?,
                    material,
                }),
                Err(error) => {
                    self.set_report("cache_error", error.to_string().into());
                    None
                }
            }
        };

        let cached = caching
            .as_ref()
            .filter(|_| return !self.options.format_first)
            .and_then(|caching| {
                return caching.store.load_workspace(
                    caching.workspace_key.as_deref()?,
                    &fingerprint,
                    &root,
                    caching.material.binary(),
                );
            });
        self.set_report(
            "cache",
            match (&caching, &cached) {
                (None, _) if self.options.no_cache => "disabled",
                (None, _) => "unavailable",
                (Some(_), Some(_)) => "workspace-hit",
                (Some(_), None) => "miss",
            }
            .into(),
        );

        if let Some(entry) = &cached {
            self.set_report("library", entry.library().clone());

            if let Some(binary) = entry.library_binary() {
                self.set_report("library_binary", binary.clone());
            }
        }

        let all_packages = BTreeSet::new();

        // Checking reads the project in place. Fixing edits and re-verifies a
        // copy so that the project changes only through the final transaction.
        if check {
            workspace::validate_metadata(&root, &root_metadata)?;

            let mut pending = None;
            let mut pending_probes = None;
            let mut first = if let Some(entry) = cached {
                entry.into_result()
            } else {
                let probes = caching.as_ref().map(|caching| {
                    return caching.probes(&root, &root_metadata);
                });
                let probes = probes.transpose()?;
                let mut first = self.lint(
                    &root,
                    temporary.path(),
                    &target,
                    "initial",
                    &root,
                    &all_packages,
                    probe_context(probes.as_ref(), &original).as_ref(),
                )?;
                pending_probes = probes.zip(first.pending_probes.take());
                pending = caching
                    .as_ref()
                    .and_then(|caching| return self.workspace_entry(caching, &first, false));
                first
            };

            let baseline_document =
                if self.options.baseline.is_some() || self.options.write_baseline.is_some() {
                    let fingerprints = baseline::fingerprints(&root, &first.findings)?;
                    if let Some(path) = &self.options.baseline {
                        let matched =
                            baseline::filter(path, &coverage, &fingerprints, &mut first.findings)?;
                        self.set_report("baseline_matched", json!(matched));
                    }

                    Some(baseline::document(&fingerprints, &coverage))
                } else {
                    None
                };
            self.report_first(&first)?;

            cargo::check_interrupted()?;

            workspace::assert_snapshot(&root, &original, limit, &exclusions, &gitignores)?;

            if let Some((store, update)) = pending_probes {
                store.commit(update)?;
            }

            if let (Some(caching), Some(entry)) = (&caching, pending) {
                caching.save(&fingerprint, &entry)?;
            }

            if let Some(path) = &self.options.write_baseline {
                let document = baseline_document
                    .as_ref()
                    .ok_or_else(|| return failure("missing baseline document"))?;

                report::write_report(path, document)?;
                self.set_report("baseline_written", json!(path));
                self.set_report("status", "baselined".into());

                return Ok(0);
            }

            self.set_report(
                "status",
                if first.findings.is_empty() {
                    "passed"
                } else {
                    "violations"
                }
                .into(),
            );

            return Ok(u8::from(!first.findings.is_empty()));
        }

        let mut changed = BTreeMap::new();
        let mut verified = None;
        match cached {
            Some(entry) if entry.is_clean() => {
                // The verified clean result of this exact source state needs
                // no replica or compiler run; the formatter is still rechecked.
                self.report_first(&entry.into_result())?;

                cargo::check_interrupted()?;
            }
            cached => {
                if caching.is_some() {
                    replica::prune_stale_replicas();
                }

                let checkout = replica::prepare(
                    &root,
                    temporary.path(),
                    &original,
                    &exclusions,
                    &gitignores,
                    caching.is_some(),
                )?;
                let replica = checkout.path.clone();
                let metadata = self.metadata(&replica, true)?;
                let scopes = workspace::validate_metadata(&replica, &metadata)?;
                let probes = caching
                    .as_ref()
                    .filter(|_| return checkout.persistent)
                    .map(|caching| return caching.probes(&replica, &metadata))
                    .transpose()?;

                let mut reusable_layout = None;
                let formatted = if self.options.format_first {
                    // Establish declaration groups before rustfmt sorts imports within
                    // them. Otherwise removing blank lines destroys the group's order
                    // before the whitespace-only lint can reconstruct its boundaries.
                    let mut layout = self.lint(
                        &replica,
                        temporary.path(),
                        &target,
                        "declarations",
                        &root,
                        &all_packages,
                        probe_context(probes.as_ref(), &original).as_ref(),
                    )?;

                    workspace::assert_snapshot(
                        &replica,
                        &original,
                        limit,
                        &exclusions,
                        &gitignores,
                    )?;

                    publish_probes(probes.as_ref(), &mut layout)?;
                    let no_edits = layout.edits.is_empty();
                    layout
                        .edits
                        .retain(|edit| return edit.rule == "statement_spacing_item_spacing");
                    self.set_report("preformat_declaration_edits", json!(layout.edits.len()));
                    self.set_report("preformat_findings", json!(layout.findings));
                    protocol::apply(&replica, &layout.edits)?;
                    self.fmt(&replica, true)?;

                    let formatted =
                        workspace::scan(&replica, limit, &exclusions, &gitignores, false)?;

                    if formatted == original {
                        if no_edits {
                            reusable_layout = Some(layout);
                        }

                        None
                    } else {
                        Some(formatted)
                    }
                } else {
                    None
                };

                let before_lint = formatted.as_ref().unwrap_or(&original);
                let first = if let Some(layout) = reusable_layout {
                    layout
                } else if let Some(entry) = cached {
                    entry.into_result()
                } else {
                    let mut first = self.lint(
                        &replica,
                        temporary.path(),
                        &target,
                        "initial",
                        &root,
                        &all_packages,
                        probe_context(probes.as_ref(), before_lint).as_ref(),
                    )?;

                    workspace::assert_snapshot(
                        &replica,
                        before_lint,
                        limit,
                        &exclusions,
                        &gitignores,
                    )?;

                    publish_probes(probes.as_ref(), &mut first)?;

                    // The replica held exactly the original sources, so this
                    // result describes the project itself.
                    if formatted.is_none()
                        && !path_sensitive
                        && let Some(caching) = &caching
                        && let Some(entry) = self.workspace_entry(caching, &first, false)
                    {
                        caching.save(&fingerprint, &entry)?;
                    }

                    first
                };
                self.report_first(&first)?;

                cargo::check_interrupted()?;

                if first.findings.iter().any(|finding| {
                    return finding.get("fixable").and_then(Value::as_bool) != Some(true);
                }) {
                    return Err(failure(
                        "at least one finding has no unambiguous machine-applicable fix",
                    ));
                }

                let mut replica_state = None;

                if !first.findings.is_empty() || !first.edits.is_empty() || formatted.is_some() {
                    let edited;
                    let candidate = if first.edits.is_empty() {
                        before_lint
                    } else {
                        protocol::apply(&replica, &first.edits)?;
                        edited = workspace::scan(&replica, limit, &exclusions, &gitignores, false)?;

                        &edited
                    };

                    self.fmt(&replica, false)?;

                    let selection = scopes.as_ref().and_then(|scopes| {
                        // Unqualified CLI features can resolve differently with -p.
                        if !self.options.features.is_empty() {
                            return None;
                        }
                        return changed_packages(scopes, &replica, &first, before_lint)
                            .map(|packages| return (scopes, packages));
                    });
                    let packages = selection
                        .as_ref()
                        .map_or(&all_packages, |(_, packages)| return packages);
                    let mut second = self.lint(
                        &replica,
                        temporary.path(),
                        &target,
                        "fixed",
                        &root,
                        packages,
                        probe_context(probes.as_ref(), candidate).as_ref(),
                    )?;

                    workspace::assert_snapshot(
                        &replica,
                        candidate,
                        limit,
                        &exclusions,
                        &gitignores,
                    )?;

                    publish_probes(probes.as_ref(), &mut second)?;

                    let complete = selection.is_none();

                    if let Some((scopes, packages)) = selection {
                        merge_unselected(scopes, &packages, &first, &mut second);
                    }

                    verify_fixed(&first, &second)?;

                    if candidate.keys().ne(original.keys()) {
                        return Err(failure(
                            "validation created or deleted project files; unsupported path-sensitive build",
                        ));
                    }

                    for (relative, state) in candidate {
                        if original.get(relative) != Some(state) {
                            if !relative.ends_with(".rs") {
                                return Err(failure(format!(
                                    "validation modified a non-Rust project file: {relative}"
                                )));
                            }

                            changed.insert(relative.clone(), fs::read(replica.join(relative))?);
                        }
                    }

                    if complete
                        && first.cacheable
                        && !path_sensitive
                        && let Some(caching) = &caching
                        && let Some(entry) = self.workspace_entry(caching, &second, true)
                    {
                        verified = Some((cache::snapshot_fingerprint(candidate)?, entry));
                    }

                    replica_state = Some(candidate.clone());
                }

                let saved = replica::save_manifest(
                    &checkout,
                    replica_state.as_ref().unwrap_or(before_lint),
                );
                self.best_effort(saved);
            }
        }

        self.set_report("proposed_files", json!(changed.keys().collect::<Vec<_>>()));
        cargo::check_interrupted()?;

        if self.options.dry_run {
            workspace::assert_snapshot(&root, &original, limit, &exclusions, &gitignores)?;
            if self.identity(&root)? != identity {
                return Err(failure("formatter identity changed during verification"));
            }

            if self.options.diff {
                let mut patch = String::new();
                for (name, bytes) in &changed {
                    patch.push_str(&diff::unified(
                        name,
                        &fs::read_to_string(root.join(name))?,
                        str::from_utf8(bytes)?,
                    )?);
                }

                self.set_report("diff", patch.into());
            }

            workspace::assert_snapshot(&root, &original, limit, &exclusions, &gitignores)?;

            self.set_report(
                "status",
                if changed.is_empty() {
                    "passed"
                } else {
                    "would-fix"
                }
                .into(),
            );
            self.set_report(
                "verified",
                json!({
                    "rustfmt_candidate": true, "second_lint_run_clean": true,
                    "concurrent_edits_guarded": true, "code_comment_literal_tokens_preserved": true,
                    "rustfmt_original_directory": false,
                }),
            );

            temporary.close()?;

            return Ok(u8::from(!changed.is_empty()));
        }

        let final_check = || {
            if self.identity(&root)? != identity {
                return Err(failure("formatter identity changed during the transaction"));
            }
            return self.fmt(&root, false);
        };

        if changed.is_empty() {
            workspace::assert_snapshot(&root, &original, limit, &exclusions, &gitignores)?;

            let mut final_check = final_check;
            final_check()?;
        } else {
            transaction::commit(
                &root,
                &original,
                &changed,
                final_check,
                limit,
                &exclusions,
                &gitignores,
            )?;
        }

        self.set_report("changed_files", json!(changed.keys().collect::<Vec<_>>()));
        self.set_report(
            "status",
            if changed.is_empty() {
                "passed"
            } else {
                "fixed"
            }
            .into(),
        );
        self.set_report(
            "verified",
            json!({
                "rustfmt_candidate": true, "rustfmt_original_directory": true,
                "second_lint_run_clean": true, "concurrent_edits_guarded": true,
                "code_comment_literal_tokens_preserved": true,
            }),
        );

        // The committed sources are the candidate the second run verified clean.
        if let (Some(caching), Some((fingerprint, entry))) = (&caching, verified) {
            let saved = caching.save(&fingerprint, &entry);
            self.best_effort(saved);
        }

        temporary.close()?;

        return Ok(0);
    }

    fn coverage(&self, exclusions: &[PathBuf]) -> Value {
        let mut features: Vec<_> = self
            .options
            .features
            .iter()
            .flat_map(|value| return value.split(','))
            .collect();
        features.sort_unstable();
        features.dedup();

        return json!({
            "workspace": true, "all_targets": true, "features": features,
            "all_features": self.options.all_features, "no_default_features": self.options.no_default_features,
            "target": self.options.target,
            "snapshot_exclusions": exclusions,
        });
    }

    fn report_first(&mut self, first: &protocol::LintResult) -> Result<()> {
        let mut counts: BTreeMap<&str, u64> = BTreeMap::new();

        for finding in &first.findings {
            let rule = finding
                .get("rule")
                .and_then(Value::as_str)
                .ok_or_else(|| return failure("invalid finding rule"))?;
            *counts.entry(rule).or_default() += 1;
        }

        self.set_report("rule_counts", json!(counts));
        self.set_report("findings", json!(first.findings));
        self.set_report("checked_files", json!(first.checked_files));
        self.set_report("skipped_boundaries", json!(first.skipped_boundaries));
        return Ok(());
    }

    fn workspace_entry(
        &self,
        caching: &Caching,
        result: &protocol::LintResult,
        clean: bool,
    ) -> Option<cache::WorkspaceEntry> {
        if !result.cacheable {
            return None;
        }

        let library = self.report.get("library")?.clone();
        let binary = caching.material.binary().cloned();

        return Some(if clean {
            cache::WorkspaceEntry::clean(result, library, binary)
        } else {
            cache::WorkspaceEntry::new(result, library, binary)
        });
    }
}

struct Caching {
    store: cache::Store,
    material: cache::Material,
    workspace_key: Option<String>,
}

impl Caching {
    fn save(&self, fingerprint: &str, entry: &cache::WorkspaceEntry) -> Result<()> {
        return self.workspace_key.as_ref().map_or(Ok(()), |key| {
            return self.store.save_workspace(key, fingerprint, entry);
        });
    }

    fn probes(&self, root: &Path, metadata: &Value) -> Result<cache::ProbeStore> {
        return Ok(self.store.probes(self.material.run_key(root)?, metadata));
    }
}

fn publish_probes(
    store: Option<&cache::ProbeStore>,
    result: &mut protocol::LintResult,
) -> Result<()> {
    if let (Some(store), Some(update)) = (store, result.pending_probes.take()) {
        store.commit(update)?;
    }

    return Ok(());
}

fn has_build_scripts(metadata: &Value) -> bool {
    let members = metadata
        .get("workspace_members")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);

    return metadata
        .get("packages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|package| {
            return package
                .get("id")
                .is_some_and(|id| return members.contains(id));
        })
        .flat_map(|package| {
            return package
                .get("targets")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice);
        })
        .flat_map(|target| {
            return target
                .get("kind")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice);
        })
        .any(|kind| return kind == "custom-build");
}

fn probe_context<'run>(
    store: Option<&'run cache::ProbeStore>,
    snapshot: &'run workspace::Snapshot,
) -> Option<cache::ProbeContext<'run>> {
    return store.map(|store| return cache::ProbeContext { store, snapshot });
}

fn changed_packages<'scope>(
    scopes: &'scope workspace::PackageScopes,
    root: &Path,
    initial: &protocol::LintResult,
    snapshot: &workspace::Snapshot,
) -> Option<BTreeSet<&'scope str>> {
    if initial.edits.is_empty() {
        return None;
    }

    let packages = initial
        .edits
        .iter()
        .map(|edit| {
            return scopes.owner(Path::new(&edit.relative));
        })
        .collect::<Option<BTreeSet<_>>>()?;

    if packages.len() == scopes.len() {
        return None;
    }

    for file in &initial.checked_files {
        scopes.owner(Path::new(file))?;
        if snapshot.get(file)?.link.is_some() {
            return None;
        }
    }

    // Metadata omits cross-package #[path] and include_str! inputs.
    scopes.covers_compiler_inputs(root, &initial.artifacts, &initial.run_id)?;
    return Some(packages);
}

fn merge_unselected(
    scopes: &workspace::PackageScopes,
    packages: &BTreeSet<&str>,
    first: &protocol::LintResult,
    second: &mut protocol::LintResult,
) {
    for (file, hash) in &first.token_hashes {
        if scopes
            .owner(Path::new(file))
            .is_some_and(|owner| return !packages.contains(owner))
        {
            second
                .token_hashes
                .entry(file.clone())
                .or_insert_with(|| return hash.clone());
            second.checked_files.push(file.clone());
        }
    }

    second.checked_files.sort_unstable();
    second.checked_files.dedup();
}

fn verify_fixed(first: &protocol::LintResult, second: &protocol::LintResult) -> Result<()> {
    if !second.findings.is_empty() || !second.edits.is_empty() {
        return Err(failure(
            "candidate is not a lint fixed point; the complete transaction was rejected",
        ));
    }

    if first.checked_files != second.checked_files {
        return Err(failure(
            "compiler coverage changed between the original and candidate runs",
        ));
    }

    if first.token_hashes != second.token_hashes {
        return Err(failure(
            "candidate changed code/comment/literal tokens; transaction rejected",
        ));
    }
    return Ok(());
}

// Preserve Python json.dumps(sort_keys=True)'s ASCII and separator encoding: this
// digest is a public report field, not merely an internal snapshot identifier.
fn source_fingerprint(snapshot: &workspace::Snapshot) -> Result<String> {
    let mut encoded = String::from("{");
    for (index, (name, state)) in snapshot.iter().enumerate() {
        if index != 0 {
            encoded.push_str(", ");
        }

        let quoted = serde_json::to_string(name)?;
        for character in quoted.chars() {
            if character.is_ascii() {
                encoded.push(character);
            } else {
                use std::fmt::Write;
                for unit in character.encode_utf16(&mut [0; 2]) {
                    write!(encoded, "\\u{unit:04x}")?;
                }
            }
        }

        encoded.push_str(": \"");
        encoded.push_str(&state.digest);
        encoded.push('"');
    }

    encoded.push('}');

    return Ok(workspace::digest(encoded.as_bytes()));
}
