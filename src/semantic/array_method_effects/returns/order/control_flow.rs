use super::*;

impl Transition<'_> {
    pub(super) fn preserves_memory(&self, step: &Step, state: &FoldState) -> bool {
        use Boundary::*;
        matches!(step, Step::Write(base, ..) if state.private_sites[*base])
            || matches!(
                self,
                Self::Control(Register | RegisterRecovery | Cleanup | Resume)
                    | Self::Load(_)
                    | Self::Observe(..)
                    | Self::PrivateLoad(..)
            )
    }
}

impl HandlerJoins<'_> {
    pub(super) fn link(&mut self, a: usize, b: usize) {
        self.next[a] = b;
        self.prev[b] = a;
    }

    pub(super) fn group(&self, i: usize) -> Option<HandlerRange> {
        if self.body.steps.get(i) != Some(&Step::Control(Boundary::Register)) {
            return None;
        }
        let mut inner = i;
        while self.body.steps.get(self.next[inner]) == Some(&Step::Control(Boundary::Register)) {
            let candidate = self.next[inner];
            if self.next[self.mate[self.mate[candidate]]] != self.mate[inner] {
                break;
            }
            inner = candidate;
        }
        Some(HandlerRange {
            register: i,
            inner,
            cleanup: self.mate[inner],
            resume: self.mate[self.mate[i]],
        })
    }

    // Give a group one entry. The remaining registrations are local
    // to the selected alternative. They still protect one another in
    // reverse order, including a panic inside an earlier cleanup.
    pub(super) fn handler_body(&mut self, h: HandlerRange) -> Option<(usize, usize)> {
        let outer = self.mate[h.register];
        if h.register != h.inner {
            let first = self.next[h.register];
            let protected = self.next[h.inner];
            self.link(h.register, protected);
            let last = self.prev[h.cleanup];
            self.link(h.inner, h.cleanup);
            self.link(self.prev[outer], self.next[outer]);
            self.link(last, outer);
            self.link(outer, first);
        }
        (self.next[outer] != h.resume).then_some((self.next[outer], self.prev[h.resume]))
    }

    // Match the ordered operations between registrations. A load number
    // includes its index and reaching memory version. Fresh sites and
    // opaque evaluations keep their lexical identity.
    pub(super) fn same(&self, a: usize, b: usize, pairs: &mut Vec<(Id, Id)>) -> bool {
        match (&self.body.steps[a], &self.body.steps[b]) {
            (Step::Control(Boundary::Guard | Boundary::Discard), _) => false,
            // Compare a nested choice by its interned transfer before
            // pairing any of its definitions. A failed match then stops
            // here instead of rescanning the same divergent subtree.
            (Step::Control(Boundary::Fork), Step::Control(Boundary::Fork)) => {
                self.operations[self.mate[a]] == self.operations[self.mate[b]]
            }
            (Step::Control(x), Step::Control(y)) => x == y,
            _ if self.operations[a] != self.operations[b] => false,
            (Step::Eval(x), Step::Eval(y)) => {
                pairs.push((*y, *x));
                true
            }
            _ => true,
        }
    }

    pub(super) fn same_cleanup(
        &self,
        left: HandlerRange,
        right: HandlerRange,
        pairs: &mut Vec<(Id, Id)>,
    ) -> bool {
        let (mut a, mut b) = (left.cleanup, right.cleanup);
        while a != left.resume && b != right.resume {
            if !self.same(a, b, pairs) {
                return false;
            }
            a = self.next[a];
            b = self.next[b];
        }
        a == left.resume && b == right.resume
    }

    // A choice of protected calls can have unrelated continuations.
    // Move the choice into the common dynamic scope, just after the
    // shared prefix. Both the normal and exceptional entries to a
    // cleanup then use the same call, with the original resume target.
    // No graph edge crosses from a cleanup into a sibling's clone.
    pub(super) fn factor_prefix(
        &mut self,
        fork: usize,
        arm: usize,
        join: usize,
        last_effects: (usize, usize),
        pairs: &mut Vec<(Id, Id)>,
    ) -> Option<(usize, usize)> {
        use Boundary::*;
        let (mut a, mut b) = (self.next[fork], self.next[arm]);
        let (mut left, mut right) = (arm, join);
        let mut pending = 0usize;
        let mut looping = false;
        let mut split = None;
        while a != left && b != right && self.same(a, b, pairs) {
            match self.body.steps[a] {
                Step::Control(Register | RegisterRecovery) => pending += 1,
                Step::Control(kind @ (Cleanup | While | Repeat)) => {
                    // Only remove matched closing boundaries. An outer
                    // continuation specific to one arm must stay there.
                    if self.mate[a] != self.prev[left] || self.mate[b] != self.prev[right] {
                        break;
                    }
                    left = self.mate[a];
                    right = self.mate[b];
                    if kind == Cleanup {
                        pending -= 1;
                        // Even when the body starts with a choice, its
                        // common entry lets share_transfers compare calls
                        // in the same dynamic context after the join.
                        if pending == 0 && !looping {
                            split = Some((a, b, left, right, pairs.len()));
                        }
                    } else {
                        looping = true;
                    }
                }
                Step::Control(Panic | Test) => {}
                Step::Control(_) | Step::Exit(_) => break,
                // A pending registration protects the rest of that
                // arm. A loop also needs equal back-edge storage:
                // branch-local stores can affect the next iteration.
                Step::Eval(id)
                    if matches!(self.body.nodes[id], Node::Call(..))
                        && pending == 0
                        && left != arm
                        && (!looping || last_effects == (a, b)) =>
                {
                    split = Some((a, b, left, right, pairs.len()));
                }
                _ => {}
            }
            a = self.next[a];
            b = self.next[b];
        }
        let (a, b, left, right, count) = split?;
        pairs.truncate(count);
        let head = self.next[fork];
        let suffixes = [(self.next[a], left), (self.next[b], right)];
        self.link(self.prev[arm], self.next[join]);
        self.link(self.prev[fork], head);
        self.link(a, fork);
        for ((first, end), (entry, exit)) in suffixes.into_iter().zip([(fork, arm), (arm, join)]) {
            if first == end {
                self.link(entry, exit);
            } else {
                self.link(entry, first);
                self.link(self.prev[end], exit);
            }
        }
        self.link(join, left);
        Some((a, b))
    }

    pub(super) fn merge(
        &mut self,
        fork: usize,
        arm: usize,
        join: usize,
        pairs: &mut Vec<(Id, Id)>,
    ) -> bool {
        let (mut a, mut b) = (self.next[fork], self.next[arm]);
        let mut different = None;
        let mut open = Vec::new();
        let mut invoked = false;
        while a != arm || b != join {
            let (left, right) = (self.group(a), self.group(b));
            if left.is_some() || right.is_some() {
                open.push((left, right));
                if let Some(h) = left {
                    a = self.next[h.inner];
                }
                if let Some(h) = right {
                    b = self.next[h.inner];
                }
                continue;
            }
            if let Some(&(l, r)) = open.last()
                && (l.is_some_and(|h| h.cleanup == a) || r.is_some_and(|h| h.cleanup == b))
            {
                if l.is_some_and(|h| h.cleanup != a) || r.is_some_and(|h| h.cleanup != b) {
                    return false;
                }
                open.pop();
                let save = pairs.len();
                let equal = l
                    .zip(r)
                    .is_some_and(|(x, y)| self.same_cleanup(x, y, pairs));
                if !equal {
                    pairs.truncate(save);
                    // Different registration points cannot choose arms
                    // independently. Keep their original correlation.
                    if different.replace((l, r)).is_some() {
                        self.multiple = true;
                        return false;
                    }
                }
                if let Some(h) = l {
                    a = self.next[h.resume];
                }
                if let Some(h) = r {
                    b = self.next[h.resume];
                }
                continue;
            }
            if a == arm || b == join || !self.same(a, b, pairs) {
                return false;
            }
            if let Step::Eval(i) = self.body.steps[a] {
                invoked |= matches!(self.body.nodes[i], Node::Call(..));
            }
            a = self.next[a];
            b = self.next[b];
        }
        if !invoked || !open.is_empty() {
            return false;
        }
        let Some((left, right)) = different else {
            return false;
        };
        // Retain the protected sequence with its registration. If the
        // other arm had no handler, its empty cleanup is a real bypass
        // on both the normal and exceptional edges.
        let before = self.prev[fork];
        let after = self.next[join];
        let kept = if let Some(h) = left {
            self.link(before, self.next[fork]);
            self.link(self.prev[arm], after);
            h
        } else {
            for pair in pairs {
                *pair = (pair.1, pair.0);
            }
            self.link(before, self.next[arm]);
            self.link(self.prev[join], after);
            right.expect("one handler")
        };
        let bodies = [left, right].map(|part| part.and_then(|h| self.handler_body(h)));
        let mut end = self.mate[kept.register];
        for (start, part) in [fork, arm].into_iter().zip(bodies) {
            self.link(end, start);
            end = start;
            if let Some((first, last)) = part {
                self.link(start, first);
                end = last;
            }
        }
        self.link(end, join);
        self.link(join, kept.resume);
        true
    }
}

impl HandlerJoins<'_> {
    pub(super) fn protected(
        &self,
        order: &[usize],
        pos: &[usize],
        start: usize,
        end: usize,
    ) -> Option<Protected> {
        use Boundary::*;
        let mut work = Vec::new();
        let mut stack = Vec::new();
        let mut cleanup = None;
        let mut i = start;
        while i < end {
            let index = order[i];
            match self.body.steps[index] {
                Step::Control(Register) if cleanup.is_none() => stack.push((work.len(), index)),
                Step::Control(Cleanup) if !stack.is_empty() && cleanup.is_none() => {
                    cleanup = Some(work.len());
                    // All registrations must unwind together. A jump
                    // to a different scope still needs its own graph.
                    for &(_, reg) in stack.iter().rev() {
                        if order.get(i) != Some(&self.mate[reg]) {
                            return None;
                        }
                        i = pos[self.mate[order[i]]];
                        if i >= end {
                            return None;
                        }
                        i += 1;
                    }
                    continue;
                }
                Step::Control(
                    Register | RegisterRecovery | Cleanup | Resume | Guard | Discard | Fork | Arm
                    | Join,
                ) => return None,
                _ => work.push(index),
            }
            i += 1;
        }
        Some(Protected {
            work,
            cleanup,
            end,
            arms: std::collections::LinkedList::from([stack]),
        })
    }

    pub(super) fn emit(&self, plan: Protected, pos: &[usize], out: &mut Vec<Piece>) {
        use Boundary::*;
        let at = plan.cleanup.expect("shared unwind");
        let mut positions = vec![false; at + 1];
        for &(pos, _) in plan.arms.iter().flatten() {
            positions[pos] = true;
        }
        let mut stages = Vec::new();
        for (i, registered) in positions.into_iter().enumerate() {
            if registered {
                stages.push(i);
                out.push(Piece::Control(Register));
            }
            if i < at {
                out.push(Piece::Op(plan.work[i]));
            }
        }
        out.push(Piece::Control(PathCleanup(stages.len())));
        let arms = plan.arms.len();
        for (i, mut stack) in plan.arms.into_iter().enumerate() {
            if i > 0 {
                out.push(Piece::Control(Arm));
            }
            if i + 1 < arms {
                out.push(Piece::Control(Fork));
            }
            // A failure in one cleanup must continue through the
            // remaining handlers of this arm only.
            out.extend((0..stack.len()).map(|_| Piece::Control(Register)));
            for (stage, &offset) in stages.iter().enumerate().rev() {
                if stage + 1 < stages.len() {
                    out.push(Piece::Control(Landing(stage)));
                }
                while let Some(&(_, reg)) = stack.last().filter(|(p, _)| *p == offset) {
                    stack.pop();
                    let cleanup = self.mate[reg];
                    out.push(Piece::Range(pos[cleanup]..pos[self.mate[cleanup]] + 1));
                }
            }
        }
        out.extend((1..arms).map(|_| Piece::Control(Join)));
        out.push(Piece::Control(Resume));
        out.extend(plan.work[at..].iter().copied().map(Piece::Op));
    }

    pub(super) fn staged(
        &self,
        order: &[usize],
        redirects: &mut Vec<(Id, Id)>,
    ) -> Option<Vec<Step>> {
        use Boundary::*;
        let mut pos = vec![0; self.body.steps.len()];
        for (i, &v) in order.iter().enumerate() {
            pos[v] = i;
        }
        let mut plans: HashMap<usize, Protected> = HashMap::new();
        let mut forks = Vec::new();
        for (i, &index) in order.iter().enumerate() {
            match self.body.steps[index] {
                Step::Control(Fork) => forks.push((i, None)),
                Step::Control(Arm) => forks.last_mut().expect("fork").1 = Some(i),
                Step::Control(Join | Discard) => {
                    let (fork, arm) = forks.pop().expect("fork");
                    let Some(arm) = arm else {
                        continue;
                    };
                    if self.body.steps[index] != Step::Control(Join) {
                        continue;
                    }
                    let mut take = |start, end| {
                        if plans.get(&start).is_some_and(|p| p.end == end) {
                            plans.remove(&start)
                        } else {
                            self.protected(order, &pos, start, end)
                        }
                    };
                    let (left, right) = (take(fork + 1, arm), take(arm + 1, i));
                    let saved = redirects.len();
                    let common = left.as_ref().zip(right.as_ref()).and_then(|(a, b)| {
                        let at = a.cleanup.or(b.cleanup)?;
                        if a.cleanup.is_some_and(|p| p != at)
                            || b.cleanup.is_some_and(|p| p != at)
                            || a.work.len() != b.work.len()
                        {
                            return None;
                        }
                        let mut invoked = false;
                        for (&x, &y) in a.work.iter().zip(&b.work) {
                            if !self.same(x, y, redirects) {
                                return None;
                            }
                            if let Step::Eval(v) = self.body.steps[x] {
                                invoked |= matches!(self.body.nodes[v], Node::Call(..));
                            }
                        }
                        invoked.then_some(at)
                    });
                    if let Some(at) = common {
                        let mut plan = left.expect("common work");
                        plan.cleanup = Some(at);
                        plan.end = i + 1;
                        plan.arms.append(&mut right.expect("common work").arms);
                        plans.insert(fork, plan);
                    } else {
                        redirects.truncate(saved);
                        for (start, plan) in [(fork + 1, left), (arm + 1, right)] {
                            if let Some(p) = plan
                                && p.arms.len() > 1
                            {
                                plans.insert(start, p);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if plans.is_empty() {
            return None;
        }
        // Expand each retained range once. A cleanup can itself
        // contain a protected choice, so apply its plan on the same
        // work list instead of recopying a nested cleanup's events.
        let mut out = Vec::with_capacity(order.len());
        let mut todo = vec![Piece::Range(0..order.len())];
        while let Some(piece) = todo.pop() {
            match piece {
                Piece::Control(b) => out.push(Step::Control(b)),
                Piece::Op(i) => out.push(self.body.steps[i].clone()),
                Piece::Range(range) => {
                    for i in range.clone() {
                        if let Some(plan) = plans.remove(&i) {
                            todo.push(Piece::Range(plan.end..range.end));
                            let base = todo.len();
                            self.emit(plan, &pos, &mut todo);
                            todo[base..].reverse();
                            break;
                        }
                        out.push(self.body.steps[order[i]].clone());
                    }
                }
            }
        }
        debug_assert!(plans.is_empty());
        Some(out)
    }
}

pub(super) fn factor_handlers(
    body: &Program,
    operations: &[Id],
    order: &mut Vec<usize>,
    redirects: &mut Vec<(Id, Id)>,
) -> Option<Vec<Step>> {
    use Boundary::*;
    let n = body.steps.len();
    let mut graph = HandlerJoins {
        body,
        operations,
        next: vec![n; n + 1],
        prev: vec![n; n + 1],
        mate: vec![n; n],
        multiple: false,
    };
    let mut last = n;
    let mut registrations = Vec::new();
    let mut cleanups = Vec::new();
    let mut loops = Vec::new();
    let mut last_effect = n;
    let mut forks = Vec::new();
    let mut registered = 0;
    let mut pairs = Vec::new();
    for &i in order.iter() {
        graph.link(last, i);
        last = i;
        match body.steps[i] {
            Step::Control(Register | RegisterRecovery) => {
                registered += 1;
                registrations.push(i);
            }
            Step::Control(Cleanup) => {
                graph.mate[registrations.pop().expect("registration")] = i;
                cleanups.push(i);
            }
            Step::Control(Resume) => graph.mate[cleanups.pop().expect("cleanup")] = i,
            Step::Control(While | Repeat) => loops.push(i),
            Step::Control(Done) => graph.mate[loops.pop().expect("loop")] = i,
            Step::Control(Fork) => forks.push((i, None, registered, false)),
            // Guard failure enters the other arm after executing the
            // first prefix. These invocations are not mutually exclusive.
            Step::Control(Guard) => forks.last_mut().expect("guard").3 = true,
            Step::Control(Arm) => forks.last_mut().expect("fork").1 = Some((i, last_effect)),
            Step::Control(Join | Discard) => {
                let (fork, arm, start, guarded) = forks.pop().expect("fork");
                graph.mate[fork] = i;
                if !guarded
                    && registered != start
                    && let Some((arm, left_effect)) = arm
                    && body.steps[i] == Step::Control(Join)
                {
                    pairs.clear();
                    graph.link(i, n);
                    if !graph.merge(fork, arm, i, &mut pairs) {
                        pairs.clear();
                        let Some((common, removed)) = graph.factor_prefix(
                            fork,
                            arm,
                            i,
                            (left_effect, last_effect),
                            &mut pairs,
                        ) else {
                            continue;
                        };
                        if (left_effect, last_effect) == (common, removed) {
                            last_effect = common;
                        }
                    }
                    redirects.append(&mut pairs);
                    last = graph.prev[n];
                }
            }
            Step::Eval(id) if !matches!(body.nodes[id], Node::Call(..)) => {}
            Step::Control(Panic | Test) => {}
            _ => last_effect = i,
        }
    }
    graph.link(last, n);
    order.clear();
    let mut i = graph.next[n];
    while i != n {
        order.push(i);
        i = graph.next[i];
    }
    if graph.multiple {
        graph.staged(order, redirects)
    } else {
        None
    }
}

impl TransferOrder {
    pub(super) fn new(steps: usize) -> Self {
        let mut unwind = Vec::with_capacity(steps + 1);
        unwind.push(usize::MAX);
        Self {
            steps: Vec::with_capacity(steps),
            unwind,
        }
    }

    pub(super) fn push(&mut self, index: usize) {
        self.steps.push(index);
        self.unwind.push(usize::MAX);
    }

    // The region has only one normal storage state. Keep its possible
    // unwind in the gap at that state, under the same enclosing handlers.
    // Each step visited here is removed, even for nested regions.
    pub(super) fn collapse(&mut self, start: usize, mut entry: PathState) -> PathState {
        self.steps.truncate(start);
        while self.unwind.len() > start + 1 {
            let edge = self.unwind.pop().expect("region gap");
            self.unwind[start] = self.unwind[start].min(edge);
        }
        entry.panic |= self.unwind[start] != usize::MAX;
        entry
    }

    pub(super) fn merge(&mut self, fork: usize, arm: usize) {
        let len = arm - fork - 1;
        debug_assert_eq!(self.steps.len() - arm - 1, len);
        // Compact the retained arm in place. Charge the copy and union
        // to the equally long discarded arm, even for nested choices.
        self.steps.copy_within(fork + 1..arm, fork);
        self.steps.truncate(arm - 1);
        for i in fork..arm {
            let edge = self.unwind[i + 1].min(self.unwind[i + 2 + len]);
            self.unwind[i] = if i == fork {
                self.unwind[i].min(edge)
            } else {
                edge
            };
        }
        self.unwind.truncate(arm);
    }

    pub(super) fn finish(mut self) -> Vec<usize> {
        // The original capacity includes every retained panic. Fill the
        // gaps backwards so that we never overwrite an unread step.
        let mut extra = self.unwind.iter().filter(|&&i| i != usize::MAX).count();
        self.steps.resize(self.steps.len() + extra, 0);
        for (i, edge) in self.unwind.into_iter().enumerate().rev() {
            if extra == 0 {
                break;
            }
            if edge != usize::MAX {
                extra -= 1;
                self.steps[i + extra] = edge;
            }
            if i > 0 {
                self.steps[i - 1 + extra] = self.steps[i - 1];
            }
        }
        self.steps
    }
}

pub(super) fn route_jumps(steps: &mut Vec<Step>) {
    use Boundary::*;
    let jump = |s: &Step| matches!(s, Step::Control(Break | Continue) | Step::Exit(_));
    if !steps
        .windows(2)
        .any(|p| jump(&p[0]) && p[1] == Step::Control(Cleanup))
    {
        return;
    }
    let mut pending = Vec::new();
    let input = std::mem::take(steps);
    steps.reserve_exact(input.len());
    for step in input {
        match step {
            Step::Control(Cleanup) => {
                pending.push(if steps.last().is_some_and(jump) {
                    steps.pop()
                } else {
                    None
                });
            }
            Step::Control(Resume) => {
                steps.push(step);
                steps.extend(pending.pop().expect("cleanup"));
                continue;
            }
            _ => {}
        }
        steps.push(step);
    }
}

pub(super) fn acyclic_entries(steps: &[Step]) -> Vec<bool> {
    use Boundary::*;
    let mut entries = vec![false; steps.len()];
    let mut loops = Vec::new();
    let mut forks = Vec::new();
    let mut normal = true;
    for (i, step) in steps.iter().enumerate() {
        match step {
            Step::Control(While | Repeat) => {
                loops.push((i, false, normal));
                normal = true;
            }
            Step::Control(Fork) => forks.push((normal, normal)),
            Step::Control(Arm) => {
                let (entry, left) = forks.last_mut().expect("fork");
                *left = normal;
                normal = *entry;
            }
            Step::Control(Join) => normal |= forks.pop().expect("fork").1,
            Step::Control(Discard) => normal = forks.pop().expect("fork").0,
            Step::Control(Continue) => {
                if let Some(frame) = loops.last_mut() {
                    frame.1 |= normal;
                }
                normal = false;
            }
            Step::Control(Break) | Step::Exit(_) => normal = false,
            Step::Control(Done) => {
                let (start, continued, outer) = loops.pop().expect("loop");
                entries[start] = !normal && !continued;
                normal = outer;
            }
            _ => {}
        }
    }
    entries
}

impl Regions {
    pub(super) fn observe(&mut self, index: usize, step: &Step, memory: Id) {
        // The loop's output is the common memory on all its exits.
        // An optional iteration must also account for the zero-trip path.
        if matches!(
            step,
            Step::Control(Boundary::Break | Boundary::Repeat | Boundary::Test)
        ) && let Some(frame) = self.loops.last_mut()
            && frame.parent == self.enclosing
        {
            let prior = frame.exit.get_or_insert(memory);
            if *prior != memory {
                *prior = usize::MAX;
            }
            self.acyclic[index] = true;
        }
        if matches!(step, Step::Control(Boundary::Break | Boundary::Continue)) {
            self.jump = index + 1;
        } else if !matches!(step, Step::Control(b) if b.preserves_storage()) {
            self.observed = index + 1;
        }
    }

    pub(super) fn neutral(&self, start: usize) -> bool {
        self.observed.max(self.jump) <= start
    }

    pub(super) fn enter(&mut self, i: usize, start: usize, path: PathState) {
        self.loops.push(LoopRegion {
            start,
            entry: path,
            outer_jump: self.jump,
            parent: self.enclosing,
            exit: None,
        });
        if !self.acyclic[i] {
            self.back_edges.push((self.enclosing, 0));
            self.enclosing = self.back_edges.len();
        }
    }

    pub(super) fn close(
        &mut self,
        i: usize,
        output: &mut TransferOrder,
        path: &mut PathState,
    ) -> Option<PathState> {
        let LoopRegion {
            start,
            entry,
            outer_jump,
            parent,
            exit,
        } = self.loops.pop().expect("loop");
        if parent != self.enclosing {
            self.back_edges[self.enclosing - 1].1 = path.memory;
            self.enclosing = parent;
        } else if exit == Some(path.memory) {
            self.acyclic[i] = true;
        } else {
            // Preserve the positions of distinct definitions relative
            // to every exit when a single memory number cannot suffice.
            path.memory = path.id;
        }
        self.jump = outer_jump;
        self.neutral(output.steps[start])
            .then(|| output.collapse(start, entry))
    }

    pub(super) fn record(&self, state: &mut FoldState, call: Id, memory: Id) {
        // For visible writes the new version includes the callee and
        // operands. Calls preserving memory use the ordered call identity
        // to distinguish different results and serial executions.
        if let Some(transfers) = &mut state.transfers {
            transfers.insert(
                call,
                Invocation {
                    memory,
                    back_edges: self.enclosing,
                    remaining: 0,
                },
            );
        }
    }

    pub(super) fn bind(mut self, state: &mut FoldState) {
        let Some(transfers) = &mut state.transfers else {
            return;
        };
        if self.back_edges.is_empty() || transfers.len() < 2 {
            return;
        }
        // Intern from the outside in. A different back-edge definition
        // changes every enclosed input, without copying ancestor vectors.
        let mut versions = HashMap::new();
        for i in 0..self.back_edges.len() {
            let (parent, memory) = self.back_edges[i];
            let outer = if parent == 0 {
                0
            } else {
                self.back_edges[parent - 1].1
            };
            let next = versions.len() + 1;
            self.back_edges[i].1 = *versions.entry((outer, memory)).or_insert(next);
        }
        for invocation in transfers.values_mut() {
            if invocation.back_edges != 0 {
                invocation.back_edges = self.back_edges[invocation.back_edges - 1].1;
            }
        }
    }
}

impl<'a> TransferNumbers<'a> {
    pub(super) fn operation(&mut self, transition: Transition<'a>) -> Id {
        #[cfg(test)]
        storage::measure(|m| m.keys += 1);
        let next = self.operations.len() + 1;
        *self.operations.entry(transition).or_insert(next)
    }

    pub(super) fn state(&mut self, entry: Id, op: Id, value: Option<Id>) -> (Id, Option<Id>) {
        let next = self.states.len() + 1;
        *self.states.entry((entry, op)).or_insert((next, value))
    }

    pub(super) fn guard_failure(&mut self, miss: Id, failure: Id) -> PathState {
        let guard = self.operation(Transition::GuardFailure(failure));
        let (id, _) = self.state(miss, guard, None);
        PathState {
            id,
            memory: id,
            allocations: 0,
            panic: false,
        }
    }

    // Equal normal successors can still have different calls, return
    // values or exceptional paths. Keep the call's own transfer identity.
    pub(super) fn advance(
        &mut self,
        path: &mut PathState,
        op: Id,
        value: Option<Id>,
        normal: Option<Id>,
        changes: bool,
        joined: Option<Id>,
    ) -> (Id, Option<Id>) {
        let (id, first) = self.state(path.id, op, value);
        path.id = id;
        path.panic = false;
        let mut transfer = id;
        if let Some(memory) = joined {
            path.memory = memory;
        } else if changes {
            transfer = self.state(path.memory, op, None).0;
            path.memory = normal.unwrap_or(transfer);
        }
        (transfer, first)
    }
}

impl ForkState {
    pub(super) fn merge(
        self,
        discard: bool,
        path: &mut PathState,
        output: &mut TransferOrder,
        values: &mut Vec<Id>,
        redirects: &mut Vec<(Id, Id)>,
        joined_memory: &mut Option<Id>,
    ) -> Option<(Id, Id)> {
        let (left, right) = if let Some((left, end, mid)) = self.left {
            if left.id == path.id && !discard {
                // Equal transfers have the same ordered definitions.
                // Pair only eliminated values, never a representative
                // from an unrelated, still-live arm. Each discarded
                // definition is visited once, even in a deep diamond.
                debug_assert_eq!(mid - self.values, values.len() - mid);
                redirects.extend(
                    values[mid..]
                        .iter()
                        .copied()
                        .zip(values[self.values..mid].iter().copied()),
                );
                values.truncate(mid);
                output.merge(self.start, end);
                path.panic |= left.panic;
                return None;
            }
            if left.memory == path.memory {
                *joined_memory = Some(path.memory);
            }
            (left.id, path.id)
        } else {
            if path.memory == self.other.memory {
                *joined_memory = Some(path.memory);
            }
            (path.id, self.other.id)
        };
        *path = self.entry;
        Some((left, right))
    }
}
