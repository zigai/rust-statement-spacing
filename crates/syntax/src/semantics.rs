use rust_statement_spacing_core::{ByteRange, Facts, Place, RuleMask};
use std::collections::BTreeSet;

#[derive(Clone, Debug, Eq, PartialEq)]
/// Compiler-resolved operation contributing to a unit relationship.
pub enum EventKind {
    /// Read of a local place.
    Read,
    /// Introduction of a binding.
    Define,
    /// Assignment or exposure of a place through a mutable reference/raw address.
    Write,
    /// Use of a place as a method receiver.
    Receiver,
    /// Receiver compiler-adjusted to a mutable reference.
    MutatingReceiver,
    /// Resolved identity of a direct source expression-statement call.
    DirectCallee(String),
    /// Compiler-confirmed Result/Option inspection.
    Inspect,
    /// Operation whose effects could not be resolved.
    Unknown,
}

#[derive(Clone, Debug)]
/// One compiler event located in normalized original source.
pub struct Event {
    /// Event span in normalized source bytes.
    pub range: ByteRange,
    /// Operation performed at this span.
    pub kind: EventKind,
    /// Resolved local place, when the operation identifies one.
    pub place: Option<Place>,
}

#[derive(Clone, Debug)]
/// Active compiler node corresponding to a direct source unit.
pub struct Anchor {
    /// Compiler-node span in normalized source bytes.
    pub range: ByteRange,
    /// Opaque compiler identity used to scope diagnostics.
    pub id: usize,
    /// Spacing lints enabled at this compiler node.
    pub enabled: RuleMask,
}

#[derive(Clone, Debug, Default)]
/// Compiler anchors and local-place events for one source file.
pub struct SemanticIndex {
    /// Active original-source nodes eligible for linting.
    pub anchors: Vec<Anchor>,
    /// Resolved reads, definitions, writes, receivers, and checks.
    pub events: Vec<Event>,
}

impl SemanticIndex {
    /// Finds an exact-start anchor, permitting an optional trailing semicolon.
    pub fn anchor(&self, range: ByteRange) -> Option<&Anchor> {
        return self
            .anchors
            .iter()
            .filter(|anchor| {
                return anchor.range.start == range.start
                    && anchor.range.end <= range.end
                    && range.end - anchor.range.end <= 1;
            })
            .max_by_key(|anchor| return anchor.range.end);
    }

    /// Aggregates events within a unit, excluding deferred bodies.
    ///
    /// `declaration` limits binding definitions; `header` and `first_body` select
    /// control-flow inputs. Opaque or unknown operations make the facts unknown.
    pub fn facts(
        &self,
        range: ByteRange,
        declaration: Option<ByteRange>,
        header: Option<ByteRange>,
        first_body: &[ByteRange],
        deferred: &[ByteRange],
        opaque: bool,
    ) -> Facts {
        let in_deferred = |event: &&Event| {
            return deferred
                .iter()
                .any(|body| return body.contains(event.range));
        };

        let events: Vec<_> = self
            .events
            .iter()
            .filter(|event| return range.contains(event.range) && !in_deferred(event))
            .collect();

        let deferred_events: Vec<_> = if deferred.is_empty() {
            Vec::new()
        } else {
            self.events.iter().filter(in_deferred).collect()
        };

        return aggregate(
            &events,
            &deferred_events,
            range,
            declaration,
            header,
            first_body,
            opaque,
        );
    }

    /// Creates synthetic anchors for structural tests, without resolved events.
    /// Production callers must supply compiler anchors instead.
    pub fn structural_anchors(ranges: impl IntoIterator<Item = ByteRange>) -> Self {
        return Self {
            anchors: ranges
                .into_iter()
                .enumerate()
                .map(|(id, range)| {
                    return Anchor {
                        range,
                        id,
                        enabled: RuleMask::all(),
                    };
                })
                .collect(),
            events: Vec::new(),
        };
    }

    /// Collects resolved places read inside the supplied source range.
    pub fn local_reads(&self, range: ByteRange) -> BTreeSet<Place> {
        return self
            .events
            .iter()
            .filter(|event| return event.kind == EventKind::Read && range.contains(event.range))
            .filter_map(|event| return event.place.clone())
            .collect();
    }
}

fn aggregate(
    events: &[&Event],
    deferred_events: &[&Event],
    range: ByteRange,
    declaration: Option<ByteRange>,
    header: Option<ByteRange>,
    first_body: &[ByteRange],
    opaque: bool,
) -> Facts {
    let mut facts = Facts {
        known: !opaque
            && !events
                .iter()
                .any(|event| return event.kind == EventKind::Unknown),
        ..Facts::default()
    };

    if !deferred_events.is_empty() {
        let locals: BTreeSet<_> = deferred_events
            .iter()
            .filter(|event| return event.kind == EventKind::Define)
            .filter_map(|event| {
                return event
                    .place
                    .as_ref()
                    .map(|place| return place.local.as_str());
            })
            .collect();

        facts.captures = deferred_events
            .iter()
            .filter(|event| return event.kind != EventKind::Define)
            .filter_map(|event| return event.place.as_ref())
            .filter(|place| return !locals.contains(place.local.as_str()))
            .cloned()
            .collect();
    }

    let reads = Reads::new(events);
    for event in events {
        if let EventKind::DirectCallee(callee) = &event.kind {
            if event.range.start == range.start && range.end - event.range.end <= 1 {
                facts.direct_callees.insert(callee.clone());
            }

            continue;
        }

        let Some(place) = &event.place else {
            continue;
        };

        match &event.kind {
            EventKind::Define => {
                if declaration.is_some_and(|pat| return pat.contains(event.range)) {
                    facts.definitions.insert(place.clone());
                }
            }
            EventKind::Read => {
                // Do not add `self` as an incidental aggregate read when the
                // original written access was actually `self.cache`.
                if !reads.incidental(event.range, place) {
                    facts.reads.insert(place.clone());
                    facts.whole_body_reads.insert(place.clone());
                    if header.is_some_and(|h| return h.contains(event.range)) {
                        facts.header_reads.insert(place.clone());
                    }

                    if first_body.iter().any(|b| return b.contains(event.range)) {
                        facts.first_body_reads.insert(place.clone());
                    }
                }
            }
            EventKind::Write => {
                facts.writes.insert(place.clone());
            }
            EventKind::Receiver => {
                facts.receivers.insert(place.clone());
            }
            EventKind::MutatingReceiver => {
                facts.mutating_receivers.insert(place.clone());
            }
            EventKind::Inspect => {
                if header.is_some_and(|h| return h.contains(event.range)) {
                    // Multiple inspected values are deliberately not a narrow pair.
                    if facts.check_of.as_ref().is_some_and(|p| return p != place) {
                        facts.check_of = None;
                        facts.known = false;
                    } else {
                        facts.check_of = Some(place.clone());
                    }
                }
            }
            EventKind::Unknown | EventKind::DirectCallee(_) => {}
        }
    }

    return facts;
}

struct Read<'index> {
    local: &'index str,
    range: ByteRange,
    depth: usize,
}

struct Reads<'index> {
    by_local: Vec<Read<'index>>,
}

impl<'index> Reads<'index> {
    fn new(events: &[&'index Event]) -> Self {
        let mut by_local: Vec<_> = events
            .iter()
            .filter(|event| return event.kind == EventKind::Read)
            .filter_map(|event| {
                return event.place.as_ref().map(|place| {
                    return Read {
                        local: place.local.as_str(),
                        range: event.range,
                        depth: place.projections.len(),
                    };
                });
            })
            .collect();

        if by_local.len() > 1 {
            by_local.sort_unstable_by(|a, b| {
                return a.local.cmp(b.local).then(a.range.start.cmp(&b.range.start));
            });
        }

        return Self { by_local };
    }

    fn incidental(&self, range: ByteRange, place: &Place) -> bool {
        if self.by_local.len() < 2 {
            return false;
        }

        let local = place.local.as_str();
        let first = self
            .by_local
            .partition_point(|read| return read.local < local);
        let end = self.by_local.partition_point(|read| {
            return read.local < local || (read.local == local && read.range.start <= range.start);
        });

        return self.by_local.get(first..end).is_some_and(|outers| {
            return outers.iter().any(|outer| {
                return outer.depth > place.projections.len()
                    && outer.range != range
                    && outer.range.contains(range);
            });
        });
    }
}

pub(crate) struct PreparedSemantics<'index> {
    anchors: Vec<&'index Anchor>,
    events: Vec<(usize, &'index Event)>,
    // Events whose start lies after their end cannot be located by start offset.
    irregular: Vec<(usize, &'index Event)>,
}

impl<'index> PreparedSemantics<'index> {
    pub(crate) fn new(index: &'index SemanticIndex) -> Self {
        let mut anchors: Vec<_> = index.anchors.iter().collect();
        anchors.sort_by_key(|anchor| return anchor.range.start);

        let (mut events, irregular): (Vec<_>, Vec<_>) = index
            .events
            .iter()
            .enumerate()
            .partition(|(_, event)| return event.range.start <= event.range.end);
        events.sort_by_key(|(_, event)| return event.range.start);

        return Self {
            anchors,
            events,
            irregular,
        };
    }

    pub(crate) fn anchor(&self, range: ByteRange) -> Option<&'index Anchor> {
        let first = self
            .anchors
            .partition_point(|anchor| return anchor.range.start < range.start);
        return self
            .anchors
            .get(first..)
            .unwrap_or_default()
            .iter()
            .take_while(|anchor| return anchor.range.start == range.start)
            .filter(|anchor| {
                return anchor.range.end <= range.end && range.end - anchor.range.end <= 1;
            })
            .max_by_key(|anchor| return anchor.range.end)
            .copied();
    }

    fn starting_within(
        &self,
        start: usize,
        end: usize,
    ) -> impl Iterator<Item = &(usize, &'index Event)> {
        let first = self
            .events
            .partition_point(|(_, event)| return event.range.start < start);
        let last = self
            .events
            .partition_point(|(_, event)| return event.range.start <= end);

        return self
            .events
            .get(first..last)
            .unwrap_or_default()
            .iter()
            .chain(&self.irregular);
    }

    // Matches `SemanticIndex::facts` only when `deferred` holds disjoint bodies
    // in source order, such as the outermost deferred descendants of a unit.
    pub(crate) fn facts(
        &self,
        range: ByteRange,
        declaration: Option<ByteRange>,
        header: Option<ByteRange>,
        first_body: &[ByteRange],
        deferred: &[ByteRange],
        opaque: bool,
    ) -> Facts {
        let in_deferred = |event: &Event| {
            let after = deferred.partition_point(|body| return body.start <= event.range.start);
            return after
                .checked_sub(1)
                .and_then(|body| return deferred.get(body))
                .is_some_and(|body| return body.contains(event.range));
        };

        let mut indexed: Vec<_> = self
            .starting_within(range.start, range.end)
            .filter(|(_, event)| return range.contains(event.range) && !in_deferred(event))
            .collect();
        // Inspection order decides between competing checked places.
        indexed.sort_unstable_by_key(|(index, _)| return *index);
        let events: Vec<_> = indexed
            .into_iter()
            .map(|(_, event)| return *event)
            .collect();

        let deferred_events: Vec<_> = match (deferred.first(), deferred.last()) {
            (Some(first), Some(last)) => self
                .starting_within(first.start, last.end)
                .map(|(_, event)| return *event)
                .filter(|event| return in_deferred(event))
                .collect(),
            _ => Vec::new(),
        };

        return aggregate(
            &events,
            &deferred_events,
            range,
            declaration,
            header,
            first_body,
            opaque,
        );
    }
}
