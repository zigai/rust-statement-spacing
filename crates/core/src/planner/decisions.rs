//! Boundary eligibility and priority arbitration shared by every planning phase.

use crate::model::{Gap, Rule, RuleMask, Scope, Unit, UnitList};

#[derive(Clone, Copy)]
pub(super) struct ListView<'list> {
    pub(super) units: &'list [Unit],
    pub(super) gaps: &'list [Gap],
    pub(super) executable_count: usize,
    pub(super) scope: Scope,
}

impl<'list> ListView<'list> {
    pub(super) fn new(list: &'list UnitList, gaps: &'list [Gap]) -> Self {
        return Self {
            units: &list.units,
            gaps,
            executable_count: list.executable_count,
            scope: list.scope,
        };
    }
}

#[derive(Clone, Debug)]
pub(super) struct Decision {
    pub(super) blanks: usize,
    pub(super) rule: Rule,
    pub(super) message: &'static str,
    priority: u8,
    pub(super) anchor: Option<usize>,
}

pub(super) fn enabled(global_rules: RuleMask, unit: &Unit, rule: Rule) -> bool {
    return global_rules.has(rule) && unit.enabled.has(rule);
}

pub(super) fn blocked(list: &ListView<'_>, i: usize) -> bool {
    let Some(gap) = list.gaps.get(i) else {
        return true;
    };

    let Some(unit) = list.units.get(i) else {
        return true;
    };

    let Some(next_unit) = list.units.get(i + 1) else {
        return true;
    };

    return gap.protected
        || unit.protected
        || next_unit.protected
        || !unit.active
        || !next_unit.active;
}

pub(super) fn put(
    global_rules: RuleMask,
    list: &ListView<'_>,
    decisions: &mut [Option<Decision>],
    i: usize,
    decision: Decision,
) -> bool {
    let Some(next_unit) = list.units.get(i + 1) else {
        return false;
    };
    if blocked(list, i) || !enabled(global_rules, next_unit, decision.rule) {
        return false;
    }

    let Some(slot) = decisions.get_mut(i) else {
        return false;
    };
    if slot
        .as_ref()
        .is_some_and(|old| return old.priority >= decision.priority)
    {
        return false;
    }

    *slot = Some(decision);
    return true;
}

pub(super) fn separate(rule: Rule, priority: u8, message: &'static str) -> Decision {
    return Decision {
        blanks: 1,
        rule,
        priority,
        message,
        anchor: None,
    };
}

pub(super) fn join(rule: Rule, message: &'static str) -> Decision {
    return Decision {
        blanks: 0,
        rule,
        priority: 100,
        message,
        anchor: None,
    };
}

pub(super) fn optional_join(rule: Rule) -> Decision {
    let mut decision = join(rule, "remove this separator within a cohesive phase");
    decision.priority = 20;
    return decision;
}

pub(super) fn mandatory_join(decision: &Decision) -> bool {
    return decision.blanks == 0 && decision.priority == 100;
}

pub(super) fn effective_blank(
    list: &ListView<'_>,
    decisions: &[Option<Decision>],
    i: usize,
    normalize: bool,
) -> usize {
    if let Some(Some(d)) = decisions.get(i) {
        return d.blanks;
    }
    return list.gaps.get(i).map_or(0, |g| {
        if normalize && g.joinable && !blocked(list, i) {
            return 0;
        }
        return g.blank_lines;
    });
}
