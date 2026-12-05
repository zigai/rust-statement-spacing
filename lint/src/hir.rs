//! Compiler-version-sensitive semantic extraction. No lexical name resolver.

use std::collections::HashMap;

use rust_statement_spacing_core::Place;
use rustc_hir::def::{DefKind, Res};
use rustc_hir::def_id::DefId;
use rustc_hir::{self as hir, Expr, ExprKind, Pat, PatKind, QPath};
use rustc_lint::LateContext;
use rustc_middle::ty;
use rustc_span::{Symbol, kw, sym};

#[derive(Default)]
pub struct Keys {
    locals: HashMap<hir::HirId, String>,
    callees: HashMap<DefId, String>,
    fields: HashMap<Symbol, String>,
}

impl Keys {
    pub fn local(&mut self, id: hir::HirId) -> String {
        self.locals
            .entry(id)
            .or_insert_with(|| format!("{id:?}"))
            .clone()
    }

    pub fn callee(&mut self, id: DefId) -> String {
        self.callees
            .entry(id)
            .or_insert_with(|| format!("{id:?}"))
            .clone()
    }

    pub fn place(&mut self, expression: &Expr<'_>) -> Option<Place> {
        match expression.kind {
            ExprKind::Path(QPath::Resolved(_, path)) => {
                let Res::Local(id) = path.res else {
                    return None;
                };
                Some(Place {
                    local: self.local(id),
                    projections: Vec::new(),
                    is_self: path
                        .segments
                        .last()
                        .is_some_and(|s| s.ident.name == kw::SelfLower),
                })
            }
            ExprKind::Field(base, field) => {
                let mut place = self.place(base)?;
                let name = field.name;
                place.projections.push(
                    self.fields
                        .entry(name)
                        .or_insert_with(|| format!(".{name}"))
                        .clone(),
                );
                Some(place)
            }
            ExprKind::Index(base, _, _) => {
                let mut place = self.place(base)?;
                place.projections.push("[]".into());
                Some(place)
            }
            ExprKind::AddrOf(_, _, inner) | ExprKind::DropTemps(inner) => self.place(inner),
            // Dereference/alias analysis is intentionally not invented here.
            _ => None,
        }
    }
}

/// Resolves only a direct source free call, transparently unwrapping `?`.
pub fn direct_callee(cx: &LateContext<'_>, expression: &Expr<'_>) -> Option<DefId> {
    match expression.kind {
        ExprKind::DropTemps(inner) => direct_callee(cx, inner),
        ExprKind::Match(scrutinee, _, hir::MatchSource::TryDesugar(_)) => {
            // The scrutinee is compiler-generated Try::branch(original_operand).
            // Never record that generated callee as the user's operation.
            let ExprKind::Call(_, [operand]) = scrutinee.kind else {
                return None;
            };
            direct_callee(cx, operand)
        }
        ExprKind::Call(callee, _) if !expression.span.from_expansion() => {
            let ExprKind::Path(path) = &callee.kind else {
                return None;
            };
            let Res::Def(DefKind::Fn, id) = cx.qpath_res(path, callee.hir_id) else {
                return None;
            };
            Some(id)
        }
        _ => None,
    }
}

pub fn mutable_receiver(cx: &LateContext<'_>, receiver: &Expr<'_>) -> bool {
    return matches!(
        cx.typeck_results().expr_ty_adjusted(receiver).kind(),
        ty::Ref(_, _, hir::Mutability::Mut)
    );
}

fn standard_adt(cx: &LateContext<'_>, expression: &Expr<'_>) -> bool {
    let ty = cx.typeck_results().expr_ty(expression).peel_refs();
    let ty::Adt(adt, _) = ty.kind() else {
        return false;
    };
    cx.tcx.is_diagnostic_item(sym::Result, adt.did())
        || cx.tcx.is_diagnostic_item(sym::Option, adt.did())
}

fn inspected_local(keys: &mut Keys, cx: &LateContext<'_>, expression: &Expr<'_>) -> Option<Place> {
    let mut inner = expression;
    while let ExprKind::AddrOf(_, _, next) | ExprKind::DropTemps(next) = inner.kind {
        inner = next;
    }
    if !matches!(inner.kind, ExprKind::Path(QPath::Resolved(_, path)) if matches!(path.res, Res::Local(_)))
        || !standard_adt(cx, expression)
    {
        return None;
    }
    keys.place(inner)
}

pub fn pattern_check(
    keys: &mut Keys,
    cx: &LateContext<'_>,
    pat: &Pat<'_>,
    init: &Expr<'_>,
) -> Option<Place> {
    // A typed refutable non-binding pattern on standard Option/Result cannot be
    // a user-defined enum which merely has a variant spelled Some or Err.
    if matches!(pat.kind, PatKind::Binding(..) | PatKind::Wild) {
        return None;
    }
    inspected_local(keys, cx, init)
}

pub fn inspection(keys: &mut Keys, cx: &LateContext<'_>, expression: &Expr<'_>) -> Option<Place> {
    match expression.kind {
        ExprKind::Let(let_expr) => pattern_check(keys, cx, let_expr.pat, let_expr.init),
        ExprKind::Match(scrutinee, _, hir::MatchSource::Normal) => {
            inspected_local(keys, cx, scrutinee)
        }
        ExprKind::MethodCall(segment, receiver, arguments, _) if arguments.is_empty() => {
            if !matches!(
                segment.ident.name.as_str(),
                "is_err" | "is_ok" | "is_some" | "is_none"
            ) {
                return None;
            }
            let checked = inspected_local(keys, cx, receiver)?;
            let def = cx
                .typeck_results()
                .type_dependent_def_id(expression.hir_id)?;
            // Resolve the actual method definition, not its spelling. Numbered
            // impl path components are intentionally not hard-coded.
            let path = cx.tcx.def_path_str(def);
            if path.starts_with("core::result::") || path.starts_with("core::option::") {
                Some(checked)
            } else {
                None
            }
        }
        _ => None,
    }
}
