//! Text graph of commit history: a column state machine that follows git's
//! layout rules, so output lines up character for character.

use crate::hash::Oid;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Padding,
    Skip,
    PreCommit,
    Commit,
    PostMerge,
    Collapsing,
}

const COLORS: [&str; 12] = [
    "\x1b[31m", "\x1b[32m", "\x1b[33m", "\x1b[34m", "\x1b[35m", "\x1b[36m", "\x1b[1;31m", "\x1b[1;32m", "\x1b[1;33m",
    "\x1b[1;34m", "\x1b[1;35m", "\x1b[1;36m",
];

#[derive(Clone, Copy)]
struct Col {
    commit: Oid,
    color: usize,
}

pub struct Graph {
    color: bool,
    commit: Option<Oid>,
    parents: Vec<Oid>,
    width: usize,
    expansion_row: usize,
    state: State,
    prev_state: State,
    commit_index: usize,
    prev_commit_index: usize,
    merge_layout: i32,
    edges_added: i32,
    prev_edges_added: i32,
    columns: Vec<Col>,
    new_columns: Vec<Col>,
    mapping: Vec<i32>,
    old_mapping: Vec<i32>,
    mapping_size: usize,
    default_color: usize,
}

struct Line {
    s: String,
    w: usize,
}

impl Graph {
    pub fn new(color: bool) -> Graph {
        Graph {
            color,
            commit: None,
            parents: vec![],
            width: 0,
            expansion_row: 0,
            state: State::Padding,
            prev_state: State::Padding,
            commit_index: 0,
            prev_commit_index: 0,
            merge_layout: 0,
            edges_added: 0,
            prev_edges_added: 0,
            columns: vec![],
            new_columns: vec![],
            mapping: vec![],
            old_mapping: vec![],
            mapping_size: 0,
            default_color: COLORS.len() - 1,
        }
    }

    fn put(&self, l: &mut Line, c: char, color: usize) {
        if self.color {
            l.s.push_str(COLORS[color % COLORS.len()]);
            l.s.push(c);
            l.s.push_str("\x1b[m");
        } else {
            l.s.push(c);
        }
        l.w += 1;
    }
    fn sp(&self, l: &mut Line, n: usize) {
        for _ in 0..n {
            l.s.push(' ');
        }
        l.w += n;
    }
    fn set_state(&mut self, s: State) {
        self.prev_state = self.state;
        self.state = s;
    }

    /// Start a new commit; parents are already limited to shown ones.
    pub fn update(&mut self, c: Oid, parents: Vec<Oid>) {
        self.commit = Some(c);
        self.parents = parents;
        self.prev_commit_index = self.commit_index;
        self.update_columns();
        self.expansion_row = 0;
        if self.state != State::Padding {
            self.state = State::Skip;
        } else if self.needs_pre_commit() {
            self.state = State::PreCommit;
        } else {
            self.state = State::Commit;
        }
    }

    fn needs_pre_commit(&self) -> bool {
        self.parents.len() >= 3
            && self.commit_index + 1 < self.columns.len()
            && self.expansion_row < self.expansion_rows()
    }
    fn dashed(&self) -> i32 {
        self.parents.len() as i32 + self.merge_layout - 3
    }
    fn expansion_rows(&self) -> usize {
        (self.dashed() * 2).max(0) as usize
    }

    fn next_color(&mut self) {
        self.default_color = (self.default_color + 1) % COLORS.len();
    }

    fn insert(&mut self, c: Oid, idx: i32) {
        let found = self.new_columns.iter().position(|x| x.commit == c);
        let i = match found {
            Some(i) => i,
            None => {
                let color = self.columns.iter().find(|x| x.commit == c).map_or(self.default_color, |x| x.color);
                self.new_columns.push(Col { commit: c, color });
                self.new_columns.len() - 1
            }
        };
        let mapping_idx: usize;
        if self.parents.len() > 1 && idx > -1 && self.merge_layout == -1 {
            // First parent of a merge: decide the layout.
            let dist = idx - i as i32;
            let shift = if dist > 1 { 2 * dist - 3 } else { 1 };
            self.merge_layout = if dist > 0 { 0 } else { 1 };
            self.edges_added = self.parents.len() as i32 + self.merge_layout - 2;
            mapping_idx = (self.width as i32 + (self.merge_layout - 1) * shift) as usize;
            self.width += 2 * self.merge_layout as usize;
        } else if self.edges_added > 0 && self.width >= 2 && Some(i as i32) == self.mapping.get(self.width - 2).copied() {
            // The added edge joins the column just to its left.
            mapping_idx = self.width - 2;
            self.edges_added = -1;
        } else {
            mapping_idx = self.width;
            self.width += 2;
        }
        self.mapping[mapping_idx] = i as i32;
    }

    fn update_columns(&mut self) {
        std::mem::swap(&mut self.columns, &mut self.new_columns);
        self.new_columns.clear();
        let max = self.columns.len() + self.parents.len();
        self.mapping_size = 2 * max;
        self.mapping = vec![-1; self.mapping_size + 2];
        self.width = 0;
        self.prev_edges_added = self.edges_added;
        self.edges_added = 0;
        let mut seen = false;
        let Some(me) = self.commit else { return };
        for i in 0..=self.columns.len() {
            let c = if i == self.columns.len() {
                if seen {
                    break;
                }
                me
            } else {
                self.columns[i].commit
            };
            if c == me {
                seen = true;
                self.commit_index = i;
                self.merge_layout = -1;
                for p in self.parents.clone() {
                    if self.parents.len() > 1 || i == self.columns.len() {
                        self.next_color();
                    }
                    self.insert(p, i as i32);
                }
                if self.parents.is_empty() {
                    self.width += 2;
                }
            } else {
                self.insert(c, -1);
            }
        }
        while self.mapping_size > 1 && self.mapping[self.mapping_size - 1] < 0 {
            self.mapping_size -= 1;
        }
    }

    fn mapping_correct(&self) -> bool {
        (0..self.mapping_size).all(|i| self.mapping[i] < 0 || self.mapping[i] == (i / 2) as i32)
    }

    fn pad(&self, l: &mut Line) {
        if l.w < self.width {
            self.sp(l, self.width - l.w);
        }
    }

    /// Produce the next line; returns true when it is the commit line.
    pub fn next_line(&mut self) -> (String, bool) {
        let mut l = Line { s: String::new(), w: 0 };
        let mut shown = false;
        match self.state {
            State::Padding => self.padding(&mut l),
            State::Skip => {
                l.s.push_str("...");
                l.w += 3;
                let s = if self.needs_pre_commit() { State::PreCommit } else { State::Commit };
                self.set_state(s);
            }
            State::PreCommit => self.pre_commit(&mut l),
            State::Commit => {
                self.commit_line(&mut l);
                shown = true;
            }
            State::PostMerge => self.post_merge(&mut l),
            State::Collapsing => self.collapsing(&mut l),
        }
        self.pad(&mut l);
        (l.s, shown)
    }

    fn padding(&self, l: &mut Line) {
        for c in &self.new_columns {
            self.put(l, '|', c.color);
            self.sp(l, 1);
        }
    }

    fn pre_commit(&mut self, l: &mut Line) {
        let mut seen = false;
        for i in 0..self.columns.len() {
            let c = self.columns[i];
            if Some(c.commit) == self.commit {
                seen = true;
                self.put(l, '|', c.color);
                self.sp(l, self.expansion_row);
            } else if seen && self.expansion_row == 0 {
                let ch = if self.prev_state == State::PostMerge && self.prev_commit_index < i { '\\' } else { '|' };
                self.put(l, ch, c.color);
            } else if seen {
                self.put(l, '\\', c.color);
            } else {
                self.put(l, '|', c.color);
            }
            self.sp(l, 1);
        }
        self.expansion_row += 1;
        if !self.needs_pre_commit() {
            self.set_state(State::Commit);
        }
    }

    fn commit_line(&mut self, l: &mut Line) {
        let mut seen = false;
        for i in 0..=self.columns.len() {
            let col = self.columns.get(i).copied();
            let c = match col {
                Some(c) => c.commit,
                None if seen => break,
                None => match self.commit {
                    Some(c) => c,
                    None => break,
                },
            };
            if Some(c) == self.commit {
                seen = true;
                l.s.push('*');
                l.w += 1;
                if self.parents.len() > 2 {
                    let dashed = self.dashed();
                    for k in 0..dashed.max(0) {
                        let m = self.mapping[(self.commit_index as i32 + k + 2) as usize * 2];
                        let color = self.new_columns.get(m.max(0) as usize).map_or(0, |c| c.color);
                        self.put(l, '-', color);
                        self.put(l, if k == dashed - 1 { '.' } else { '-' }, color);
                    }
                }
            } else if let Some(col) = col {
                let ch = if seen && self.edges_added > 1 {
                    '\\'
                } else if seen && self.edges_added == 1 {
                    if self.prev_state == State::PostMerge && self.prev_edges_added > 0 && self.prev_commit_index < i {
                        '\\'
                    } else {
                        '|'
                    }
                } else if self.prev_state == State::Collapsing
                    && self.old_mapping.get(2 * i + 1) == Some(&(i as i32))
                    && self.mapping.get(2 * i).is_some_and(|&m| m < i as i32)
                {
                    '/'
                } else {
                    '|'
                };
                self.put(l, ch, col.color);
            }
            self.sp(l, 1);
        }
        let s = if self.parents.len() > 1 {
            State::PostMerge
        } else if self.mapping_correct() {
            State::Padding
        } else {
            State::Collapsing
        };
        self.set_state(s);
    }

    fn color_of(&self, c: &Oid) -> usize {
        self.new_columns.iter().find(|x| x.commit == *c).map_or(0, |x| x.color)
    }

    fn post_merge(&mut self, l: &mut Line) {
        const CH: [char; 3] = ['/', '|', '\\'];
        let first = self.parents.first().copied();
        let mut seen = false;
        let mut parent_col: Option<Col> = None;
        for i in 0..=self.columns.len() {
            let col = self.columns.get(i).copied();
            let c = match col {
                Some(c) => c.commit,
                None if seen => break,
                None => match self.commit {
                    Some(c) => c,
                    None => break,
                },
            };
            if Some(c) == self.commit {
                seen = true;
                let mut idx = self.merge_layout.max(0) as usize;
                for (j, p) in self.parents.iter().enumerate() {
                    self.put(l, CH[idx.min(2)], self.color_of(p));
                    if idx == 2 {
                        if self.edges_added > 0 || j < self.parents.len() - 1 {
                            self.sp(l, 1);
                        }
                    } else {
                        idx += 1;
                    }
                }
                if self.edges_added == 0 {
                    self.sp(l, 1);
                }
            } else if let Some(col) = col {
                if seen {
                    self.put(l, if self.edges_added > 0 { '\\' } else { '|' }, col.color);
                    self.sp(l, 1);
                } else {
                    self.put(l, '|', col.color);
                    if self.merge_layout != 0 || i != self.commit_index.wrapping_sub(1) {
                        match parent_col {
                            Some(p) => self.put(l, '_', p.color),
                            None => self.sp(l, 1),
                        }
                    }
                }
                if Some(col.commit) == first {
                    parent_col = Some(col);
                }
            }
        }
        let s = if self.mapping_correct() { State::Padding } else { State::Collapsing };
        self.set_state(s);
    }

    fn collapsing(&mut self, l: &mut Line) {
        let mut used_horizontal = false;
        let mut hedge = -1i32;
        let mut hedge_target = -1i32;
        std::mem::swap(&mut self.mapping, &mut self.old_mapping);
        let n = self.mapping_size;
        self.mapping = vec![-1; self.old_mapping.len().max(n + 2)];
        for i in 0..n {
            let target = self.old_mapping[i];
            if target < 0 {
                continue;
            }
            if target * 2 == i as i32 {
                self.mapping[i] = target;
            } else if self.mapping[i - 1] < 0 {
                // Nothing to the left: move one step.
                self.mapping[i - 1] = target;
                if hedge == -1 {
                    hedge = i as i32;
                    hedge_target = target;
                    let mut j = target * 2 + 3;
                    while j < i as i32 - 2 {
                        self.mapping[j as usize] = target;
                        j += 2;
                    }
                }
            } else if self.mapping[i - 1] == target {
                // Joins the edge already there.
            } else {
                // Cross over the line to the left.
                self.mapping[i - 2] = target;
                if hedge == -1 {
                    hedge = i as i32 - 1;
                    hedge_target = target;
                    let mut j = target * 2 + 3;
                    while j < i as i32 - 2 {
                        self.mapping[j as usize] = target;
                        j += 2;
                    }
                }
            }
        }
        self.old_mapping = self.mapping.clone();
        if n > 0 && self.mapping[n - 1] < 0 {
            self.mapping_size -= 1;
        }
        for i in 0..self.mapping_size {
            let t = self.mapping[i];
            if t < 0 {
                self.sp(l, 1);
                continue;
            }
            let color = self.new_columns.get(t as usize).map_or(0, |c| c.color);
            if t * 2 == i as i32 {
                self.put(l, '|', color);
            } else if t == hedge_target && i as i32 != hedge - 1 {
                // Horizontal run: erase all but the first segment for the next row.
                if i as i32 != t * 2 + 3 {
                    self.mapping[i] = -1;
                }
                used_horizontal = true;
                self.put(l, '_', color);
            } else {
                if used_horizontal && (i as i32) < hedge {
                    self.mapping[i] = -1;
                }
                self.put(l, '/', color);
            }
        }
        if self.mapping_correct() {
            self.set_state(State::Padding);
        }
    }

    /// Whether the current commit still has lines to print.
    pub fn finished(&self) -> bool {
        self.state == State::Padding
    }

    /// Separator between commits, drawn after `update`.
    pub fn padding_line(&mut self) -> String {
        let mut l = Line { s: String::new(), w: 0 };
        if self.state == State::Commit {
            for i in 0..self.columns.len() {
                let c = self.columns[i];
                self.put(&mut l, '|', c.color);
                if Some(c.commit) == self.commit && self.parents.len() > 2 {
                    self.sp(&mut l, (self.parents.len() - 2) * 2);
                } else {
                    self.sp(&mut l, 1);
                }
            }
            self.pad(&mut l);
            return l.s;
        }
        self.next_line().0
    }
}
