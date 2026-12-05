//! Monotone setup-group splitting over the effective boundary layout.

use super::decisions::{
    Decision, ListView, blocked, effective_blank, enabled, join, mandatory_join, optional_join,
    put, separate,
};
use super::guard_pair;
use super::visual;
use crate::config::{Bindings, Config, Expressions, GuardChain, Overflow, UseIn};
use crate::model::{Form, Rule, RuleMask, Scope, Unit, UnitKind};
use crate::relations::{
    Relationship, control_inputs, has_outputs, header_covered_by, intersects, intersects_outputs,
    relationship, set_overlaps_place, unique_feeder_before,
};

pub(super) fn apply(
    config: &Config,
    source: &str,
    global_rules: RuleMask,
    list: &ListView<'_>,
    cohesive: &[bool],
    decisions: &mut [Option<Decision>],
) {
    attach_preparation(config, source, global_rules, list, decisions);
    attach_accumulators(config, source, global_rules, list, cohesive, decisions);

    // Monotone closure: optional joins can strengthen into required separators.
    // Reconsider affected groups before exposing edits, not on a later fix pass.
    for _ in 0..=list.gaps.len() {
        let mut changed = false;

        for control in 1..list.units.len() {
            let Some(unit) = list.units.get(control) else {
                continue;
            };

            let gap = control - 1;
            let Some(gap_unit) = list.units.get(gap) else {
                continue;
            };
            if unit.kind != UnitKind::Control
                || !gap_unit.kind.ordinary()
                || !enabled(global_rules, unit, Rule::ControlFlow)
                || blocked(list, gap)
                || guard_pair(config, gap_unit, unit)
                || effective_blank(list, decisions, gap, config.grouping.join_related) > 0
                || cohesive.get(gap) == Some(&true)
            {
                continue;
            }

            if config.control_flow.compact_cleanup
                && config.grouping.expressions != Expressions::Strict
                && unit.is_empty_loop
                && gap_unit.facts.known
                && (!gap_unit.facts.writes.is_empty()
                    || !gap_unit.facts.mutating_receivers.is_empty())
            {
                continue;
            }

            if config.control_flow.guard_chain == GuardChain::Contextual
                && config.grouping.expressions != Expressions::Strict
                && config.grouping.max_before_control > 0
                && unit.is_guard
                && gap_unit.kind == UnitKind::Expression
                && intersects(
                    &gap_unit.facts.reads,
                    &unit.facts.header_reads,
                    config.grouping.self_fields,
                )
                && unit.shape.form != Form::CallCheck
            {
                if visual::validation_stages(list) {
                    changed |= put(
                        global_rules,
                        list,
                        decisions,
                        gap,
                        separate(Rule::ControlFlow, 90, "separate these validation stages"),
                    );
                }

                continue;
            }

            if config.grouping.bindings == Bindings::Multiline && unit.shape.form == Form::Loop {
                let mut start = gap;
                while start > 0
                    && !blocked(list, start - 1)
                    && effective_blank(list, decisions, start - 1, config.grouping.join_related)
                        == 0
                    && list
                        .units
                        .get(start - 1)
                        .is_some_and(|unit| return unit.kind.ordinary())
                {
                    start -= 1;
                }

                if control - start > config.grouping.max_before_control
                    && list
                        .units
                        .iter()
                        .take(control)
                        .skip(start)
                        .all(|unit| return unit.kind.is_binding())
                {
                    let scalar_count = list
                        .units
                        .iter()
                        .take(control)
                        .skip(start)
                        .filter(|unit| {
                            return unit.kind == UnitKind::Let
                                && unit.shape.mutable
                                && unit.shape.form == Form::Literal;
                        })
                        .count();

                    let boundary = if config.grouping.max_before_control > 0
                        && gap_unit.shape.form == Form::Literal
                        && gap_unit.shape.mutable
                        && scalar_count == 1
                        && !split_accumulator_run(config, list, unit, control - start, control)
                    {
                        gap.saturating_sub(1)
                    } else {
                        gap
                    };

                    let feeds_loop = config.grouping.max_before_control != 0
                        && boundary == gap
                        && list.units.get(boundary).is_some_and(|before| {
                            return list.units.get(boundary + 1).is_some_and(|after| {
                                return intersects(
                                    &before.facts.definitions,
                                    &after.facts.writes,
                                    config.grouping.self_fields,
                                ) || intersects(
                                    &before.facts.definitions,
                                    &after.facts.mutating_receivers,
                                    config.grouping.self_fields,
                                );
                            });
                        });

                    if feeds_loop {
                        continue;
                    }

                    changed |= put(
                        global_rules,
                        list,
                        decisions,
                        boundary,
                        separate(
                            Rule::ControlFlow,
                            90,
                            "keep this loop's complete setup phase intact",
                        ),
                    );
                    continue;
                }
            }

            if !unit.facts.known
                && unit.facts.writes.is_empty()
                && unit.facts.mutating_receivers.is_empty()
                && config.grouping.max_before_control != 0
            {
                continue;
            }

            let mut group_start = gap;

            while group_start > 0 {
                let previous_gap = group_start - 1;
                if blocked(list, previous_gap)
                    || effective_blank(list, decisions, previous_gap, config.grouping.join_related)
                        > 0
                    || !list
                        .units
                        .get(previous_gap)
                        .is_some_and(|u| return u.kind.ordinary())
                {
                    break;
                }

                group_start -= 1;
            }

            let mut needed = control_inputs(&unit.facts, config.grouping.use_in);
            let mut accepted_start = control;
            let mut accumulator_start = control;
            let mut unknown = false;

            for candidate in (group_start..control).rev() {
                let Some(setup) = list.units.get(candidate) else {
                    break;
                };
                if !setup.kind.ordinary() {
                    break;
                }

                if !setup.facts.known {
                    unknown = true;
                    break;
                }

                // Initializing state that the control body updates is setup even
                // when the update is nested or follows another statement. Only
                // affirmative non-deferred mutation facts extend the read scope;
                // a later read or shared receiver alone is not enough. Keep this
                // in the bounded setup scan, not an indivisible producer pair.
                let initializes_updated_state = config.grouping.expressions != Expressions::Strict
                    && (unit.facts.known || unit.shape.form == Form::Loop)
                    && config.grouping.use_in != UseIn::Header
                    && (intersects_outputs(
                        &setup.facts,
                        &unit.facts.writes,
                        config.grouping.self_fields,
                    ) || intersects_outputs(
                        &setup.facts,
                        &unit.facts.mutating_receivers,
                        config.grouping.self_fields,
                    ));

                // A bounded suffix of fresh accumulators belongs to the loop
                // that fills it, even when earlier bindings form a larger group.
                // Mutation operations alone are not fresh initializations.
                if initializes_updated_state
                    && candidate + 1 == accumulator_start
                    && (intersects(
                        &setup.facts.definitions,
                        &unit.facts.writes,
                        config.grouping.self_fields,
                    ) || intersects(
                        &setup.facts.definitions,
                        &unit.facts.mutating_receivers,
                        config.grouping.self_fields,
                    ))
                {
                    accumulator_start = candidate;
                }

                // Unknown effects cannot prove a read relationship, but do not
                // invalidate an independently resolved non-deferred mutation.
                if !unit.facts.known && !initializes_updated_state {
                    unknown = true;
                    break;
                }

                if !initializes_updated_state
                    && !needed.iter().any(|places| {
                        // Receiver-centred setup is a grouping heuristic, not a
                        // claim that the called method mutates its receiver.
                        return intersects_outputs(
                            &setup.facts,
                            places,
                            config.grouping.self_fields,
                        ) || (config.grouping.same_receiver
                            && intersects(
                                &setup.facts.receivers,
                                places,
                                config.grouping.self_fields,
                            ));
                    })
                {
                    break;
                }

                needed.push(&setup.facts.reads);
                accepted_start = candidate;
            }

            let unrelated_despite_unknown = unknown
                && accepted_start == control
                && gap_unit.facts.known
                && !has_outputs(&gap_unit.facts)
                && gap_unit.facts.receivers.is_empty()
                && unit.facts.captures.is_empty()
                && !intersects(
                    &gap_unit.facts.reads,
                    &unit.facts.header_reads,
                    config.grouping.self_fields,
                )
                && !intersects(
                    &gap_unit.facts.reads,
                    &unit.facts.first_body_reads,
                    config.grouping.self_fields,
                )
                && !intersects(
                    &gap_unit.facts.reads,
                    &unit.facts.captures,
                    config.grouping.self_fields,
                );

            if unknown
                && accepted_start == control
                && config.grouping.max_before_control != 0
                && !unrelated_despite_unknown
            {
                continue;
            }

            // A mandatory producer/check pair is indivisible, not an exemption
            // for every unrelated statement that happens to precede it.
            let mut atomic_start = control;
            while atomic_start > group_start
                && decisions
                    .get(atomic_start - 1)
                    .and_then(|d| return d.as_ref())
                    .is_some_and(mandatory_join)
            {
                atomic_start -= 1;
            }

            let mandatory = control - atomic_start;
            let total = control - group_start;
            let related = control - accepted_start;
            let limit = config.grouping.max_before_control;
            let mut boundary = match config.grouping.overflow {
                Overflow::WholeGroup => {
                    if unit.is_guard && unit.shape.exiting_guard && related == total {
                        None
                    } else if related != total || total > limit {
                        let split = split_accumulator_run(
                            config,
                            list,
                            unit,
                            control - accumulator_start,
                            control,
                        );

                        let accumulators = if split {
                            0
                        } else {
                            control - accumulator_start
                        };
                        let retained = if config.grouping.bindings == Bindings::Multiline
                            && accumulators > limit
                        {
                            mandatory
                        } else {
                            accumulators.min(limit).max(mandatory)
                        };

                        if retained == 0 {
                            Some(gap)
                        } else {
                            let start = control - retained;

                            (start > group_start).then_some(start.saturating_sub(1))
                        }
                    } else {
                        None
                    }
                }
                Overflow::RelatedSuffix => {
                    let accepted = related.min(limit).max(mandatory);
                    if accepted == 0 {
                        Some(gap)
                    } else {
                        let start = control - accepted;

                        (start > group_start).then(|| return start - 1)
                    }
                }
            };

            let lone_setup = control - accepted_start == 1
                && gap_unit.kind == UnitKind::Let
                && source
                    .get(gap_unit.code_range.as_range())
                    .is_some_and(|text| return !text.contains('\n'));

            let conditional_split = boundary.is_none()
                && config.grouping.bindings != Bindings::Preserve
                && matches!(unit.shape.form, Form::Conditional | Form::CallCheck)
                && !(unit.is_guard && unit.shape.exiting_guard)
                && lone_setup
                && !header_covered_by(
                    &gap_unit.facts.definitions,
                    &unit.facts.header_reads,
                    config.grouping.self_fields,
                );

            let traversal_split = boundary.is_none()
                && substantial_loop(config, list, unit)
                && accumulator_start == control - 1;

            if conditional_split || traversal_split {
                boundary = Some(gap);
            }

            if config.grouping.join_related
                && config.grouping.bindings != Bindings::Preserve
                && config.grouping.expressions != Expressions::Preserve
                && unit.shape.form == Form::Loop
                && accumulator_start < control
                && limit > 0
                && boundary != Some(gap)
                && !substantial_loop(config, list, unit)
                && list.gaps.get(gap).is_some_and(|gap| return gap.joinable)
            {
                changed |= put(
                    global_rules,
                    list,
                    decisions,
                    gap,
                    optional_join(Rule::ControlFlow),
                );
            }

            if let Some(mut boundary) = boundary {
                // Expand the retained suffix backwards to the start of a
                // joined component; never split a mandatory pair in its middle.
                while decisions
                    .get(boundary)
                    .and_then(|d| return d.as_ref())
                    .is_some_and(mandatory_join)
                    && boundary > group_start
                {
                    boundary -= 1;
                }

                if decisions
                    .get(boundary)
                    .and_then(|d| return d.as_ref())
                    .is_some_and(mandatory_join)
                {
                    continue;
                }

                let mut decision = separate(
                    Rule::ControlFlow,
                    90,
                    "separate excess or unrelated setup from this control-flow group",
                );
                decision.anchor = Some(unit.anchor);
                changed |= put(global_rules, list, decisions, boundary, decision);
            }
        }
        if !changed {
            break;
        }
    }
}

fn attach_preparation(
    config: &Config,
    source: &str,
    global_rules: RuleMask,
    list: &ListView<'_>,
    decisions: &mut [Option<Decision>],
) {
    if config.grouping.overflow != Overflow::WholeGroup
        || config.grouping.max_before_control == 0
        || config.grouping.bindings == Bindings::Preserve
        || matches!(
            config.grouping.expressions,
            Expressions::Strict | Expressions::Preserve
        )
    {
        return;
    }

    for (control, unit) in list.units.iter().enumerate() {
        if unit.kind != UnitKind::Control || control < 2 {
            continue;
        }

        let mut start = control - 1;

        while start > 0 {
            let gap = start - 1;
            let (Some(a), Some(b)) = (list.units.get(gap), list.units.get(start)) else {
                break;
            };
            if blocked(list, gap)
                || list.gaps.get(gap).is_none_or(|gap| {
                    return !gap.joinable || (!config.grouping.join_related && gap.blank_lines > 0);
                })
                || ![a, b].iter().all(|binding| {
                    return binding.kind == UnitKind::Let
                        && !matches!(
                            binding.shape.form,
                            Form::LetElse
                                | Form::Branch
                                | Form::Conditional
                                | Form::Closure
                                | Form::Macro
                        )
                        && source
                            .get(binding.code_range.as_range())
                            .is_some_and(|text| return !text.contains('\n'));
                })
                || relationship(&a.facts, &b.facts, &config.grouping) != Relationship::Related
            {
                break;
            }

            start = gap;
        }

        if control - start > 4 {
            continue;
        }

        for gap in start..control - 1 {
            put(
                global_rules,
                list,
                decisions,
                gap,
                join(Rule::Bindings, "keep this compact preparation chain intact"),
            );
        }
    }
}

fn substantial_loop(config: &Config, list: &ListView<'_>, unit: &Unit) -> bool {
    return unit.shape.form == Form::Loop
        && unit
            .shape
            .loop_body_statements
            .is_some_and(|count| return count > 1)
        && (list.executable_count > config.exits.short_block_max_statements
            || list.scope != Scope::Ordinary);
}

fn split_accumulator_run(
    config: &Config,
    list: &ListView<'_>,
    unit: &Unit,
    run_len: usize,
    control: usize,
) -> bool {
    if !substantial_loop(config, list, unit) {
        return false;
    }

    if run_len <= 1
        && unit
            .shape
            .loop_body_statements
            .is_some_and(|count| return count <= 2)
        && unit.shape.test_statements.is_some()
        && list
            .units
            .get(control.saturating_sub(run_len))
            .is_some_and(|setup| {
                return setup.kind == UnitKind::Let
                    && setup.shape.mutable
                    && matches!(setup.shape.form, Form::Literal | Form::Value | Form::Call);
            })
    {
        return false;
    }
    return run_len <= 1
        || unit
            .shape
            .loop_body_statements
            .is_some_and(|count| return count > 2);
}

fn attach_accumulators(
    config: &Config,
    source: &str,
    global_rules: RuleMask,
    list: &ListView<'_>,
    cohesive: &[bool],
    decisions: &mut [Option<Decision>],
) {
    if config.grouping.max_before_control == 0
        || config.grouping.use_in == UseIn::Header
        || config.grouping.bindings == Bindings::Preserve
        || matches!(
            config.grouping.expressions,
            Expressions::Strict | Expressions::Preserve
        )
    {
        return;
    }

    for (control, unit) in list.units.iter().enumerate() {
        if unit.kind != UnitKind::Control
            || control
                .checked_sub(1)
                .and_then(|gap| return cohesive.get(gap))
                == Some(&true)
        {
            continue;
        }

        let mut start = control;

        while start > 0 {
            let candidate = start - 1;
            let Some(setup) = list.units.get(candidate) else {
                break;
            };
            if blocked(list, candidate)
                || list.gaps.get(candidate).is_none_or(|gap| {
                    return !gap.joinable || (!config.grouping.join_related && gap.blank_lines > 0);
                })
                || setup.kind != UnitKind::Let
                || !setup.shape.mutable
                || !setup.facts.known
                || !matches!(
                    setup.shape.form,
                    Form::Literal | Form::Value | Form::Call | Form::Method
                )
                || source
                    .get(setup.code_range.as_range())
                    .is_none_or(|text| return text.contains('\n'))
                || !(intersects(
                    &setup.facts.definitions,
                    &unit.facts.writes,
                    config.grouping.self_fields,
                ) || intersects(
                    &setup.facts.definitions,
                    &unit.facts.mutating_receivers,
                    config.grouping.self_fields,
                ))
            {
                break;
            }

            start = candidate;
        }

        if start == control || control - start > 4 {
            continue;
        }

        let attach = !split_accumulator_run(config, list, unit, control - start, control)
            && (unit.shape.form == Form::Loop
                || control - start > 1
                || list.units.get(start..control).is_some_and(|run| {
                    return !unit.facts.header_reads.is_empty()
                        && unit.facts.header_reads.iter().all(|read| {
                            return run.iter().any(|setup| {
                                return set_overlaps_place(
                                    &setup.facts.definitions,
                                    read,
                                    config.grouping.self_fields,
                                );
                            });
                        });
                }));

        if attach {
            for gap in start..control {
                put(
                    global_rules,
                    list,
                    decisions,
                    gap,
                    join(
                        Rule::ControlFlow,
                        "keep fresh accumulators with the control flow that fills them",
                    ),
                );
            }
        } else {
            for gap in start..control - 1 {
                put(
                    global_rules,
                    list,
                    decisions,
                    gap,
                    join(
                        Rule::ControlFlow,
                        "keep fresh accumulators with the control flow that fills them",
                    ),
                );
            }

            if control > 0 {
                put(
                    global_rules,
                    list,
                    decisions,
                    control - 1,
                    separate(
                        Rule::ControlFlow,
                        90,
                        "separate this traversal from its accumulator setup",
                    ),
                );
            }
        }

        let prev_is_accumulator = start > 0
            && list.units.get(start - 1).is_some_and(|prev| {
                return prev.kind == UnitKind::Let
                    && !prev.shape.fallible
                    && prev.facts.known
                    && ((prev.shape.mutable && prev.shape.form == Form::Literal)
                        || matches!(prev.shape.form, Form::Value)
                        || ((matches!(prev.shape.form, Form::Call | Form::Method))
                            && source.get(prev.code_range.as_range()).is_some_and(|text| {
                                return !text.contains('\n') && text.contains('(');
                            })));
            });

        let prev_feeds_run =
            start > 0 && unique_feeder_before(list.units, start - 1, config.grouping.self_fields);

        if start > 0
            && !prev_is_accumulator
            && !prev_feeds_run
            && list
                .units
                .get(start - 1)
                .is_some_and(|unit| return unit.kind.is_binding())
        {
            put(
                global_rules,
                list,
                decisions,
                start - 1,
                separate(
                    Rule::ControlFlow,
                    90,
                    "separate earlier preparation from fresh accumulators",
                ),
            );
        }
    }
}
