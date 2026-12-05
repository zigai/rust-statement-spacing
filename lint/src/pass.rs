use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;

use rust_statement_spacing_core::{ByteRange, Config, Finding, Place, Rule, RuleMask, plan};
use rust_statement_spacing_syntax::{
    Anchor, Event, EventKind, ParsedSource, SemanticIndex, parse_source,
};
use rustc_errors::{
    Applicability, Diag, DiagCtxtHandle, Diagnostic, EmissionGuarantee, Level as DiagnosticLevel,
};
use rustc_hir::def_id::LOCAL_CRATE;
use rustc_hir::{self as hir, ExprKind, PatKind, StmtKind};
use rustc_lint::{LateContext, LateLintPass};
use rustc_session::impl_lint_pass;
use rustc_session::lint::Level;
use rustc_span::{BytePos, FileName, Span};
use serde::ser::{Serialize, SerializeSeq, Serializer};
use sha2::{Digest, Sha256};

use crate::hir::{Keys, direct_callee, inspection, mutable_receiver, pattern_check};
use crate::protocol::{self, ProbeDiagnostic};
use crate::spans::{self, DiagnosticAnchor};
use crate::workspace::{self, Workspace};
use crate::{
    STATEMENT_SPACING_AFTER_BLOCK, STATEMENT_SPACING_BINDINGS, STATEMENT_SPACING_CONTROL_FLOW,
    STATEMENT_SPACING_EXIT, STATEMENT_SPACING_EXPRESSIONS, STATEMENT_SPACING_ITEM_SPACING,
    STATEMENT_SPACING_LAYOUT, STATEMENT_SPACING_RESULT_CHECK,
};

struct FileData {
    path: PathBuf,
    start: BytePos,
    source: Arc<String>,
    semantics: SemanticIndex,
}

#[derive(Clone, Copy)]
struct LastFile {
    start: u32,
    end: u32,
    slot: Option<usize>,
}

struct VerifiedFile {
    format: spans::SourceFormat,
    token_hash: String,
    findings: Vec<Finding>,
}

struct Sha256Writer(Sha256);

impl Write for Sha256Writer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct TokenFingerprint<'a>(&'a ParsedSource);

impl Serialize for TokenFingerprint<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        let mut error = None;
        self.0.visit_tokens(|kind, text| {
            if error.is_none()
                && let Err(err) = seq.serialize_element(&(kind, text))
            {
                error = Some(err);
            }
        });
        if let Some(err) = error {
            return Err(err);
        }
        seq.end()
    }
}

fn verify_file(
    file: &FileData,
    config: &Config,
    edition: &str,
) -> (usize, Result<VerifiedFile, String>) {
    let mut skipped = 0;
    let result = (|| {
        let format = spans::read_source(&file.path, &file.source)?;
        let parsed = parse_source(&file.source, edition, Some(&file.semantics))?;
        let plan = plan(config, &file.source, &parsed.model)?;
        skipped = plan.skipped_boundaries;
        let candidate = rust_statement_spacing_core::apply_edits(&file.source, &plan.edits())?;
        if candidate != *file.source && !parsed.matches_candidate_tokens(&candidate, edition)? {
            return Err(
                "internal error: a proposed fix changed a code/comment/literal token".into(),
            );
        }
        let mut writer = Sha256Writer(Sha256::new());
        serde_json::to_writer(&mut writer, &TokenFingerprint(&parsed))
            .map_err(|error| error.to_string())?;
        Ok(VerifiedFile {
            format,
            token_hash: format!("{:x}", writer.0.finalize()),
            findings: plan.findings,
        })
    })();
    (skipped, result)
}

fn verify_files(
    files: &[FileData],
    config: &Config,
    edition: &str,
) -> Vec<(usize, Result<VerifiedFile, String>)> {
    let workers = thread::available_parallelism()
        .map_or(1, usize::from)
        .min(4)
        .min(files.len());
    if workers <= 1 {
        return files
            .iter()
            .map(|file| verify_file(file, config, edition))
            .collect();
    }

    let results: Vec<_> = (0..files.len()).map(|_| OnceLock::new()).collect();
    let next = AtomicUsize::new(0);
    let work = || {
        loop {
            let index = next.fetch_add(1, Ordering::Relaxed);
            let Some(file) = files.get(index) else { break };
            results[index].get_or_init(|| verify_file(file, config, edition));
        }
    };
    thread::scope(|scope| {
        for _ in 1..workers {
            scope.spawn(&work);
        }
        work();
    });
    results
        .into_iter()
        .map(|result| result.into_inner().expect("workers processed every file"))
        .collect()
}

struct SpacingDiagnostic {
    message: String,
    span: Span,
    replacement: Option<String>,
}

impl<'a, G: EmissionGuarantee> Diagnostic<'a, G> for SpacingDiagnostic {
    fn into_diag(self, dcx: DiagCtxtHandle<'a>, level: DiagnosticLevel) -> Diag<'a, G> {
        let mut diag = Diag::new(dcx, level, self.message);
        if let Some(replacement) = self.replacement {
            diag.span_suggestion(
                self.span,
                "adjust the blank-line boundary",
                replacement,
                Applicability::MachineApplicable,
            );
        } else {
            diag.help("this compact/protected layout has no safe whitespace-only fix");
        }
        diag
    }
}

// Cargo reports a target's kind, not rustc's crate type: every executable,
// including test harnesses, is a `bin`, and every library flavor a `lib`.
fn crate_classes(cx: &LateContext<'_>) -> Vec<&'static str> {
    let mut classes: Vec<_> = cx
        .tcx
        .crate_types()
        .iter()
        .map(|crate_type| match format!("{crate_type:?}").as_str() {
            "Executable" => "bin",
            "ProcMacro" => "proc-macro",
            _ => "lib",
        })
        .collect();
    classes.sort_unstable();
    classes.dedup();
    classes
}

// Cargo gives each (package, target, profile, features) unit its own
// `-C metadata`, which feeds the stable crate id, so this stays the same
// across runs for one unit and differs between units.
fn unit_id(cx: &LateContext<'_>, pkg_name: Option<&str>, crate_name: &str) -> String {
    let mut crate_types: Vec<_> = cx
        .tcx
        .crate_types()
        .iter()
        .map(|crate_type| format!("{crate_type:?}"))
        .collect();
    crate_types.sort_unstable();
    let identity = (
        pkg_name,
        crate_name,
        cx.tcx.sess.opts.test,
        cx.tcx.stable_crate_id(LOCAL_CRATE).as_u64(),
        crate_types,
    );
    let mut writer = Sha256Writer(Sha256::new());
    serde_json::to_writer(&mut writer, &identity).expect("unit identity serializes");
    format!("{:x}", writer.0.finalize())
}

pub struct Spacing {
    config: Config,
    enabled_rules: RuleMask,
    workspace: Workspace,
    files: Vec<FileData>,
    file_cache: HashMap<u32, Option<usize>>,
    last_file: Option<LastFile>,
    anchors: Vec<DiagnosticAnchor>,
    keys: Keys,
    unit_exprs: HashSet<hir::HirId>,
    active_unit_exprs: Vec<(hir::HirId, Span)>,
}

impl_lint_pass!(Spacing => [
    STATEMENT_SPACING_BINDINGS, STATEMENT_SPACING_EXPRESSIONS, STATEMENT_SPACING_CONTROL_FLOW,
    STATEMENT_SPACING_AFTER_BLOCK, STATEMENT_SPACING_EXIT, STATEMENT_SPACING_RESULT_CHECK,
    STATEMENT_SPACING_ITEM_SPACING, STATEMENT_SPACING_LAYOUT,
]);

impl Spacing {
    pub fn new(config: Config, workspace: Workspace) -> Self {
        Self {
            enabled_rules: config.enabled(),
            config,
            workspace,
            files: Vec::new(),
            file_cache: HashMap::new(),
            last_file: None,
            anchors: Vec::new(),
            keys: Keys::default(),
            unit_exprs: HashSet::new(),
            active_unit_exprs: Vec::new(),
        }
    }

    fn file_range(&mut self, cx: &LateContext<'_>, span: Span) -> Option<(usize, ByteRange)> {
        if span.is_dummy() || span.from_expansion() {
            return None;
        }
        let (lo, hi) = (span.lo(), span.hi());
        if let Some(last) = self.last_file
            && lo.0 >= last.start
            && lo.0 < last.end
            && hi.0 <= last.end
        {
            return Some((
                last.slot?,
                ByteRange::new((lo.0 - last.start) as usize, (hi.0 - last.start) as usize),
            ));
        }

        let file = cx.tcx.sess.source_map().lookup_source_file(lo);
        let start = file.start_pos.0;
        let end = file.end_position().0;
        if lo.0 < start || hi.0 > end {
            return None;
        }
        let slot = *self.file_cache.entry(start).or_insert_with(|| {
            let FileName::Real(name) = &file.name else {
                return None;
            };
            let source = file.src.as_ref()?;
            let path = workspace::canonical(name.local_path()?);
            if !self.workspace.includes(&path, source) {
                return None;
            }
            let index = self.files.len();
            self.files.push(FileData {
                path,
                start: file.start_pos,
                source: Arc::clone(source),
                semantics: SemanticIndex::default(),
            });
            Some(index)
        });
        self.last_file = Some(LastFile { start, end, slot });
        Some((
            slot?,
            ByteRange::new((lo.0 - start) as usize, (hi.0 - start) as usize),
        ))
    }

    fn anchor(&mut self, cx: &LateContext<'_>, id: hir::HirId, span: Span) {
        let Some((slot, range)) = self.file_range(cx, span) else {
            return;
        };
        let index = self.anchors.len();
        self.anchors.push(DiagnosticAnchor { hir_id: id, span });
        self.files[slot].semantics.anchors.push(Anchor {
            range,
            id: index,
            enabled: RuleMask::none(),
        });
    }

    fn event(&mut self, cx: &LateContext<'_>, span: Span, kind: EventKind, place: Option<Place>) {
        let Some((slot, range)) = self.file_range(cx, span) else {
            return;
        };
        self.files[slot]
            .semantics
            .events
            .push(Event { range, kind, place });
    }

    fn resolve_anchors(&mut self, cx: &LateContext<'_>) {
        let rules: Vec<_> = Rule::ALL
            .into_iter()
            .filter(|&rule| self.enabled_rules.has(rule))
            .collect();
        let mut levels = HashMap::new();
        for file in &mut self.files {
            let anchors = &mut file.semantics.anchors;
            // SemanticIndex selects the last visited node when ranges tie.
            anchors.sort_unstable_by_key(|a| (a.range.start, a.range.end, Reverse(a.id)));
            anchors.dedup_by_key(|a| a.range);
            for anchor in anchors {
                let id = self.anchors[anchor.id].hir_id;
                anchor.enabled = *levels.entry(id).or_insert_with(|| {
                    let mut enabled = self.enabled_rules;
                    for &rule in &rules {
                        if cx
                            .tcx
                            .lint_level_spec_at_node(crate::lint(rule), id)
                            .level()
                            == Level::Allow
                        {
                            enabled = enabled.without(rule);
                        }
                    }
                    enabled
                });
            }
        }
    }

    fn finish(&mut self, cx: &LateContext<'_>) {
        let edition = cx.tcx.sess.edition().to_string();
        let mut checked = Vec::new();
        let mut token_hashes = BTreeMap::new();
        let mut file_digests = BTreeMap::new();
        let mut diagnostics = Vec::new();
        let mut skipped_boundaries = 0;
        self.resolve_anchors(cx);
        self.files.sort_unstable_by_key(|file| file.start);
        let results = verify_files(&self.files, &self.config, &edition);
        for (file, (skipped, verified)) in self.files.iter().zip(results) {
            skipped_boundaries += skipped;
            let result = (|| -> Result<(), String> {
                let VerifiedFile {
                    format,
                    token_hash,
                    findings,
                } = verified?;
                let path = file.path.display().to_string();
                token_hashes.insert(path.clone(), token_hash);
                file_digests.insert(path.clone(), format.raw_sha256.clone());
                for finding in findings {
                    let Some(anchor) = self.anchors.get(finding.anchor) else {
                        return Err("internal error: missing diagnostic source anchor".into());
                    };
                    let span = spans::source_span(anchor.span, file.start, finding.range)
                        .ok_or("source span overflow")?;
                    let lint = crate::lint(finding.rule);
                    let replacement = finding
                        .edit
                        .map(|edit| format.original_newlines(edit.replacement));
                    // rustc fulfills `#[expect]` without reporting, so only
                    // findings it actually reports belong in the probe.
                    let level = cx.tcx.lint_level_spec_at_node(lint, anchor.hir_id).level();
                    if !matches!(level, Level::Allow | Level::Expect) {
                        let location = cx.tcx.sess.source_map().lookup_char_pos(span.lo());
                        diagnostics.push(ProbeDiagnostic {
                            rule: finding.rule.lint_name(),
                            message: finding.message.clone(),
                            file: path.clone(),
                            line: location.line,
                            column: location.col.0 + 1,
                            byte_start: format
                                .raw_offset(finding.range.start)
                                .ok_or("raw span offset overflow")?,
                            byte_end: format
                                .raw_offset(finding.range.end)
                                .ok_or("raw span offset overflow")?,
                            fixable: replacement.is_some(),
                            replacement: replacement.clone(),
                        });
                    }
                    cx.tcx.emit_node_span_lint(
                        lint,
                        anchor.hir_id,
                        span,
                        SpacingDiagnostic {
                            message: finding.message,
                            span,
                            replacement,
                        },
                    );
                }
                checked.push(path);
                Ok(())
            })();
            if let Err(error) = result {
                cx.tcx.sess.dcx().err(format!(
                    "statement_spacing: {}: {error}",
                    file.path.display()
                ));
            }
        }
        let crate_name = cx.tcx.crate_name(LOCAL_CRATE);
        let pkg_name = std::env::var("CARGO_PKG_NAME").ok();
        let unit_id = unit_id(cx, pkg_name.as_deref(), crate_name.as_str());
        let crate_types = crate_classes(cx);
        let unit = protocol::Unit {
            id: &unit_id,
            pkg_name: pkg_name.as_deref(),
            crate_name: crate_name.as_str(),
            is_test: cx.tcx.sess.opts.test,
            crate_types: &crate_types,
        };
        let results = protocol::Results {
            files: &checked,
            skipped_boundaries,
            token_hashes: &token_hashes,
            file_digests: &file_digests,
            diagnostics: &diagnostics,
        };
        if let Err(error) = protocol::emit(&unit, &results) {
            cx.tcx.sess.dcx().err(format!(
                "statement_spacing: cannot write verification handshake: {error}"
            ));
        }
    }
}

impl<'tcx> LateLintPass<'tcx> for Spacing {
    fn check_item(&mut self, cx: &LateContext<'tcx>, item: &'tcx hir::Item<'tcx>) {
        self.anchor(cx, item.hir_id(), item.span);
    }
    fn check_trait_item(&mut self, cx: &LateContext<'tcx>, item: &'tcx hir::TraitItem<'tcx>) {
        self.anchor(cx, item.hir_id(), item.span);
    }
    fn check_impl_item(&mut self, cx: &LateContext<'tcx>, item: &'tcx hir::ImplItem<'tcx>) {
        self.anchor(cx, item.hir_id(), item.span);
    }
    fn check_foreign_item(&mut self, cx: &LateContext<'tcx>, item: &'tcx hir::ForeignItem<'tcx>) {
        self.anchor(cx, item.hir_id(), item.span);
    }
    fn check_block(&mut self, cx: &LateContext<'tcx>, block: &'tcx hir::Block<'tcx>) {
        self.anchor(cx, block.hir_id, block.span);
        if let Some(tail) = block.expr {
            self.unit_exprs.insert(tail.hir_id);
        }
    }
    fn check_stmt(&mut self, cx: &LateContext<'tcx>, stmt: &'tcx hir::Stmt<'tcx>) {
        self.anchor(cx, stmt.hir_id, stmt.span);
        match stmt.kind {
            StmtKind::Expr(expression) | StmtKind::Semi(expression) => {
                self.unit_exprs.insert(expression.hir_id);
                if let Some(callee) = direct_callee(cx, expression)
                    && let Some((slot, range)) = self.file_range(cx, expression.span)
                {
                    let callee = self.keys.callee(callee);
                    self.files[slot].semantics.events.push(Event {
                        range,
                        kind: EventKind::DirectCallee(callee),
                        place: None,
                    });
                }
            }
            StmtKind::Let(local) if local.els.is_some() => {
                if let Some(init) = local.init
                    && let Some(checked) = pattern_check(&mut self.keys, cx, local.pat, init)
                {
                    self.event(cx, init.span, EventKind::Inspect, Some(checked));
                }
            }
            _ => {}
        }
    }
    fn check_pat(&mut self, cx: &LateContext<'tcx>, pat: &'tcx hir::Pat<'tcx>) {
        if let PatKind::Binding(_, id, ident, _) = pat.kind
            && let Some((slot, range)) = self.file_range(cx, ident.span)
        {
            let mut place = Place::local(self.keys.local(id));
            place.is_self = ident.name.as_str() == "self";
            self.files[slot].semantics.events.push(Event {
                range,
                kind: EventKind::Define,
                place: Some(place),
            });
        }
    }
    fn check_expr(&mut self, cx: &LateContext<'tcx>, expression: &'tcx hir::Expr<'tcx>) {
        let span = expression.span;
        let from_expansion = span.from_expansion();
        let unit = self.unit_exprs.remove(&expression.hir_id);
        if unit {
            self.active_unit_exprs.push((expression.hir_id, span));
        }
        if from_expansion {
            // Also covers the DropTemps(Match(ForLoopDesugar)) wrapper of a written `for`.
            // Keep the immediate call site and the original visit order: a
            // macro may lower to several expressions with distinct lint scopes.
            self.anchor(
                cx,
                expression.hir_id,
                span.ctxt().outer_expn_data().call_site,
            );
        } else if unit
            || self.active_unit_exprs.last().is_some_and(|&(_, root)| {
                // Desugaring can give a nested expression the unit's own range.
                span.lo() == root.lo() && span.hi().0.abs_diff(root.hi().0) <= 1
            })
        {
            self.anchor(cx, expression.hir_id, span);
        }
        match expression.kind {
            ExprKind::AddrOf(_, hir::Mutability::Mut, inner) => {
                // Mutable references and raw addresses expose this place to
                // mutation, including through nested FFI calls and pointer
                // casts. This is a possible output, not proof of a write.
                if let Some(place) = self.keys.place(inner) {
                    if !from_expansion {
                        self.event(cx, span, EventKind::Read, Some(place.clone()));
                    }
                    self.event(cx, inner.span, EventKind::Write, Some(place));
                }
            }
            ExprKind::Assign(left, _, _) | ExprKind::AssignOp(_, left, _) => {
                if let Some(place) = self.keys.place(left) {
                    self.event(cx, left.span, EventKind::Write, Some(place));
                } else {
                    self.event(cx, left.span, EventKind::Unknown, None);
                }
            }
            ExprKind::MethodCall(_, receiver, _, _) => {
                if let Some(place) = self.keys.place(receiver) {
                    let kind = if mutable_receiver(cx, receiver) {
                        self.event(cx, receiver.span, EventKind::Receiver, Some(place.clone()));
                        EventKind::MutatingReceiver
                    } else {
                        EventKind::Receiver
                    };
                    self.event(cx, receiver.span, kind, Some(place));
                }
            }
            _ => {
                if !from_expansion && let Some(place) = self.keys.place(expression) {
                    self.event(cx, span, EventKind::Read, Some(place));
                }
            }
        }
        if let Some(checked) = inspection(&mut self.keys, cx, expression) {
            // Match spans include their bodies; put the inspection on the
            // scrutinee/header so the source adapter can classify it precisely.
            let span = match expression.kind {
                ExprKind::Match(scrutinee, _, _) => scrutinee.span,
                _ => expression.span,
            };
            self.event(cx, span, EventKind::Inspect, Some(checked));
        }
    }
    fn check_expr_post(&mut self, _cx: &LateContext<'tcx>, expression: &'tcx hir::Expr<'tcx>) {
        if self
            .active_unit_exprs
            .last()
            .is_some_and(|&(id, _)| id == expression.hir_id)
        {
            self.active_unit_exprs.pop();
        }
    }
    fn check_crate_post(&mut self, cx: &LateContext<'tcx>) {
        self.finish(cx);
    }
}
