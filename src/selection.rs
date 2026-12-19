use crate::stats::{Group, Process, Report};
use std::{collections::HashSet, sync::Arc};

pub type Row = (usize, Option<usize>);

pub enum Search {
    Name(String),
    Pids(HashSet<i32>),
}

impl Search {
    pub fn new(query: &str) -> Self {
        let q = query.trim();
        // A PID must never select a similarly named app or its other helpers.
        if !q.is_empty()
            && q.bytes()
                .all(|b| b.is_ascii_digit() || b.is_ascii_whitespace())
        {
            let pids = q
                .split_whitespace()
                .map(str::parse)
                .collect::<Result<_, _>>();
            return Self::Pids(pids.unwrap_or_default());
        }
        Self::Name(q.to_lowercase())
    }

    pub fn group(&self, group: &Group) -> bool {
        matches!(self, Self::Name(q) if q.is_empty() || group.name().to_lowercase().contains(q))
    }

    pub fn matches(&self, p: &Process) -> bool {
        match self {
            Self::Pids(pids) => pids.contains(&p.pid),
            Self::Name(q) => p.name().to_lowercase().contains(q),
        }
    }

    // A search for a helper shows its parent for context, not its unrelated siblings.
    fn members<'a>(&'a self, report: &'a Report, (i, j): Row) -> impl Iterator<Item = &'a Process> {
        let group = &report.groups[i];
        let direct = j.is_some() || self.group(group);
        let processes = j.map_or(group.members.as_slice(), |j| {
            std::slice::from_ref(&group.members[j])
        });
        processes.iter().filter(move |p| direct || self.matches(p))
    }
}

type Id = (i32, u64);

fn id(p: &Process) -> Id {
    (p.pid, p.start)
}

#[derive(Clone, PartialEq)]
enum Key {
    Group(Arc<str>),
    Process(Id),
}

fn key(report: &Report, (i, j): Row) -> Key {
    let group = &report.groups[i];
    if j.is_none() && group.members.len() > 1 {
        Key::Group(group.key.clone())
    } else {
        Key::Process(id(&group.members[j.unwrap_or(0)]))
    }
}

#[derive(Default, Clone)]
pub struct Selection {
    ids: HashSet<Id>,
    cursor: Option<Key>,
    anchor: Option<Key>,
}

impl Selection {
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn index(&self, report: &Report, rows: &[Row]) -> Option<usize> {
        let cursor = self.cursor.as_ref()?;
        rows.iter().position(|&r| key(report, r) == *cursor)
    }

    pub fn contains(&self, report: &Report, row: Row, search: &Search) -> bool {
        !self.ids.is_empty()
            && search
                .members(report, row)
                .all(|p| self.ids.contains(&id(p)))
    }

    pub fn includes(&self, report: &Report, row: Row, search: &Search) -> bool {
        !self.ids.is_empty()
            && search
                .members(report, row)
                .any(|p| self.ids.contains(&id(p)))
    }

    fn first_selected(&self, report: &Report, rows: &[Row], search: &Search) -> Option<Key> {
        rows.iter()
            .enumerate()
            .find(|&(i, &row)| !expanded(rows, i) && self.includes(report, row, search))
            .map(|(_, &r)| key(report, r))
    }

    pub fn targets<'a>(&self, report: &'a Report) -> Vec<&'a Process> {
        report
            .groups
            .iter()
            .flat_map(|g| &g.members)
            .filter(|p| self.ids.contains(&id(p)))
            .collect()
    }

    fn matching<'a>(
        report: &'a Report,
        rows: &'a [Row],
        search: &'a Search,
    ) -> impl Iterator<Item = Id> + 'a {
        rows.iter()
            .filter(|r| r.1.is_none())
            .flat_map(|&row| search.members(report, row).map(id))
    }

    // Never follow a reused PID or add a new member of an already selected group.
    pub fn refresh(&mut self, report: &Report, rows: &[Row], search: &Search) {
        if self.ids.is_empty() {
            return;
        }
        self.ids = Self::matching(report, rows, search)
            .filter(|p| self.ids.contains(p))
            .collect();
        if !self
            .index(report, rows)
            .is_some_and(|i| self.contains(report, rows[i], search))
        {
            self.cursor = self.first_selected(report, rows, search);
            self.anchor = self.cursor.clone();
        }
    }

    pub fn select(
        &mut self,
        report: &Report,
        rows: &[Row],
        search: &Search,
        index: usize,
        modifiers: gpui::Modifiers,
    ) {
        let row = rows[index];
        let current = key(report, row);
        let range = self
            .anchor
            .as_ref()
            .filter(|_| modifiers.shift)
            .and_then(|anchor| rows.iter().position(|&r| key(report, r) == *anchor));
        let remove = modifiers.platform && !modifiers.shift && self.contains(report, row, search);
        if !modifiers.platform {
            self.ids.clear();
        }
        if remove {
            for p in search.members(report, row) {
                self.ids.remove(&id(p));
            }
            self.cursor = self.first_selected(report, rows, search);
        } else {
            let start = range.unwrap_or(index);
            for i in start.min(index)..=start.max(index) {
                // Crossing an expanded heading must not pull in children beyond the range.
                if i != index && i != start && expanded(rows, i) {
                    continue;
                }
                self.ids.extend(search.members(report, rows[i]).map(id));
            }
            self.cursor = Some(current);
        }
        if range.is_none() {
            self.anchor = self.cursor.clone();
        }
    }

    pub fn all(&mut self, report: &Report, rows: &[Row], search: &Search) {
        self.ids = Self::matching(report, rows, search).collect();
        self.cursor = rows.first().map(|&r| key(report, r));
        self.anchor = self.cursor.clone();
    }
}

pub fn expanded(rows: &[Row], index: usize) -> bool {
    rows[index].1.is_none()
        && rows
            .get(index + 1)
            .is_some_and(|(i, j)| *i == rows[index].0 && j.is_some())
}
