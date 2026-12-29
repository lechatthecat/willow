use super::*;

impl Storage {
    pub fn new(n: usize) -> Self {
        let mut s = Self::default();
        s.entries.resize_with(n, Entry::default);
        s
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn fresh(&mut self) -> usize {
        let id = self.entries.len();
        self.entries.push(Entry::default());
        id
    }
    pub fn fresh_site(&mut self) -> usize {
        let id = self.fresh();
        self.site(id);
        id
    }
    pub fn abstract_root(&mut self, root: usize) {
        if self.abstract_sites.insert(root) {
            #[cfg(test)]
            measure(|m| m.abstract_addresses += 1);
        }
        self.site(root);
    }
    pub fn abstract_load(&mut self, value: usize, producer: usize) {
        self.abstract_loads.insert(value, producer);
    }
    pub fn inherit_abstract_initial(&mut self, upper: &Self) {
        for &site in &upper.abstract_sites {
            self.abstract_root(site);
        }
        for (site, role, producer) in &upper.abstract_initial {
            self.store(*site, role.clone(), *producer);
        }
    }
    pub fn sites(&self, id: usize) -> &[usize] {
        &self.entries[id].sites
    }
    pub fn site(&mut self, id: usize) {
        self.seed(id, id);
    }
    // A stateless producer can have several value occurrences without
    // introducing a different identity at each occurrence. Seed the fact
    // directly: a copy from the representative value would also copy its
    // other incoming producers.
    pub fn seed(&mut self, value: usize, site: usize) {
        if self.seen.insert((value, site)) {
            self.pending.push((value, site));
        }
    }
    pub fn copy(&mut self, from: usize, to: usize) {
        #[cfg(test)]
        measure(|m| m.links += 1);
        self.copies.push((from, to));
        let src = &mut self.entries[from];
        src.uses.push(to);
        #[cfg(test)]
        measure(|m| m.attempts += src.sites.len());
        self.pending.extend(
            src.sites
                .iter()
                .map(|&site| (to, site))
                .filter(|edge| self.seen.insert(*edge)),
        );
    }
    pub fn load(&mut self, base: usize, role: Role, result: usize) {
        let role = role.storage();
        if role == Role::Any && !std::mem::replace(&mut self.wildcard_reads, true) {
            // A first wildcard subscriber may arrive after concrete slots.
            let slots: Vec<_> = self
                .slots
                .iter()
                .filter_map(|((site, role), slot)| {
                    (!matches!(role, Role::Any | Role::All)).then_some((*site, *slot))
                })
                .collect();
            for (site, slot) in slots {
                let all = self.slot(site, Role::All);
                self.copy(slot, all);
            }
        }
        self.watch(base, role, result, false);
        self.loads.push((base, result));
    }
    pub fn store(&mut self, base: usize, role: Role, value: usize) {
        self.watch(base, role, value, true);
    }
    pub(super) fn watch(&mut self, base: usize, role: Role, value: usize, store: bool) {
        self.entries[base]
            .watches
            .push((role.clone(), value, store));
        // Result subscriptions can arrive after their receiver facts. Deliver
        // those facts now; future facts are delivered by the delta worklist.
        for i in 0..self.entries[base].sites.len() {
            let site = self.entries[base].sites[i];
            self.apply_watch(site, role.clone(), value, store);
        }
    }
    pub(super) fn apply_watch(&mut self, site: usize, role: Role, v: usize, store: bool) {
        // Wildcard reads see all writes. Wildcard writes reach
        // every read without merging distinct concrete roles.
        let wildcard = role == Role::Any;
        let slot = self.slot(site, role.clone());
        if !store
            && self.abstract_sites.contains(&site)
            && let Some(&producer) = self.abstract_loads.get(&v)
            && self.abstract_initial.insert((site, role, producer))
        {
            #[cfg(test)]
            measure(|m| m.abstract_transitions += 1);
            self.abstract_root(producer);
            self.copy(producer, slot);
        }
        if store {
            self.copy(v, slot);
            if !wildcard && self.wildcard_reads {
                let all = self.slot(site, Role::All);
                self.copy(v, all);
            }
        } else {
            self.copy(slot, v);
            let other = self.slot(site, if wildcard { Role::All } else { Role::Any });
            self.copy(other, v);
        }
    }
    pub(super) fn slot(&mut self, site: usize, role: Role) -> usize {
        let role = role.storage();
        *self.slots.entry((site, role.clone())).or_insert_with(|| {
            let slot = self.entries.len();
            self.entries.push(Entry::default());
            self.contents.push((slot, site));
            self.roles.insert(slot, role);
            self.owners.insert(slot, site);
            slot
        })
    }
    // Demand only the receivers of executed operations, including
    // operands that can feed a dynamic slot. Every assignment base is
    // seeded, while constructor slots are attached to their own site.
    pub fn restrict_to_bases(&mut self, bases: impl Iterator<Item = usize>) {
        let mut incoming = vec![Vec::new(); self.entries.len()];
        for &(from, to) in self.copies.iter().chain(&self.loads) {
            incoming[to].push(from);
        }
        let mut needed = vec![false; incoming.len()];
        let mut work: Vec<_> = bases.collect();
        while let Some(id) = work.pop() {
            if !std::mem::replace(&mut needed[id], true) {
                work.append(&mut incoming[id]);
                for (_, value, store) in &self.entries[id].watches {
                    if *store {
                        work.push(*value);
                    }
                }
            }
        }
        self.pending.retain(|edge| {
            if needed[edge.0] {
                true
            } else {
                self.seen.remove(edge);
                false
            }
        });
        for (id, entry) in self.entries.iter_mut().enumerate() {
            if needed[id] {
                entry.watches.retain(|(_, to, _)| needed[*to]);
                entry.uses.retain(|&to| needed[to]);
            }
        }
    }
    pub fn solve(&mut self) {
        self.solve_with(|_, _, _| {});
    }
    // Subscribers receive each new fact once, including facts added by another
    // subscriber. This keeps dependent callable results on the same worklist.
    pub fn solve_with(&mut self, mut reached: impl FnMut(&mut Self, usize, usize)) {
        #[cfg(test)]
        measure(|m| m.queued += self.pending.len());
        while let Some((id, site)) = self.pending.pop() {
            #[cfg(test)]
            SITE_VISITS.set(SITE_VISITS.get() + 1);
            #[cfg(test)]
            let before = self.pending.len();
            let watch_count = self.entries[id].watches.len();
            self.entries[id].sites.push(site);
            reached(self, id, site);
            // A watch installed below receives this fact via copy. Send
            // the delta only to subscribers already present on arrival.
            #[cfg(test)]
            measure(|m| m.attempts += self.entries[id].uses.len());
            self.pending.extend(
                self.entries[id]
                    .uses
                    .iter()
                    .map(|&next| (next, site))
                    .filter(|edge| self.seen.insert(*edge)),
            );
            if !self.bypass.is_empty() {
                self.reached(id, Some(site));
            }
            if !self.guarded.is_empty()
                && let Some(edges) = self.guarded.remove(&(id, site))
            {
                #[cfg(test)]
                measure(|m| m.hits += edges.len());
                for (src, dst) in edges {
                    self.copy(src, dst);
                }
            }
            for i in 0..watch_count {
                let (role, v, store) = self.entries[id].watches[i].clone();
                self.apply_watch(site, role, v, store);
            }
            #[cfg(test)]
            measure(|m| {
                m.queued += self.pending.len() - before;
                m.peak = m.peak.max(
                    self.pending.capacity()
                        + self.entries.capacity()
                        + self.seen.capacity()
                        + self.copies.capacity()
                        + self.abstract_sites.capacity()
                        + self.abstract_loads.capacity()
                        + self.abstract_initial.capacity(),
                );
                m.facts += 1;
            });
        }
    }
}

impl Storage {
    // Build this reverse index only for bodies needing a point-sensitive
    // deep check. All is an auxiliary union for wildcard reads and includes
    // displaced versions, so visit the actual roles instead.
    pub fn index_contents(&mut self) {
        if self.by_site.is_empty() {
            for ((site, role), slot) in &self.slots {
                if *role != Role::All {
                    self.by_site.entry(*site).or_default().push(*slot);
                }
            }
        }
    }
    pub(super) fn reached(&mut self, base: usize, site: Option<usize>) {
        let Some(mut rules) = self.bypass.remove(&base) else {
            return;
        };
        for rule in &mut rules {
            if let Some((old, new)) = rule.held.take() {
                self.copy(old, new);
            }
            for (id, old, new) in rule.old.drain(..) {
                if Some(id) == site {
                    rule.held = Some((old, new));
                } else {
                    self.copy(old, new);
                }
            }
        }
        if rules.iter().any(|r| r.held.is_some()) {
            self.bypass.insert(base, rules);
        }
    }
    pub fn incomplete(&self, id: usize) -> bool {
        self.uncertain.contains(&id)
    }
    pub fn resolve(&mut self, roots: impl Iterator<Item = usize>) {
        self.solve();

        for &(a, b) in &self.loads {
            self.indirect.entry(a).or_default().push(b);
        }
        let mut pending: Vec<_> = roots.chain(self.abstract_sites.iter().copied()).collect();
        while let Some(i) = pending.pop() {
            if self.uncertain.insert(i) {
                let start = self.copies.len();
                self.reached(i, None);
                self.solve();
                for &(from, to) in &self.copies[start..] {
                    if self.uncertain.contains(&from) {
                        pending.push(to);
                    }
                }
                pending.extend_from_slice(&self.entries[i].uses);
                if let Some(users) = self.indirect.get(&i) {
                    pending.extend_from_slice(users);
                }
            }
        }
    }
    // Lexical order is insufficient inside shared rows and duplicated
    // cleanups. Rank the reverse CFG once: Tarjan pops a predecessor
    // component before its successors. A slot cannot have changed in any
    // component before its earliest definition. Keep the whole component
    // live at equality, including all loop-carried and recursive edges.
    pub(super) fn index_write_order(&mut self) {
        self.invalidate_live();
        if self.history.is_empty()
            || (self.flow.extra.is_empty()
                && self.normal_inputs.is_empty()
                && !self.flow.cyclic.contains(&true))
        {
            return;
        }
        for (&block, &entry) in &self.normal_inputs {
            self.flow.prev[block].push(entry);
        }
        self.component = crate::semantic::effects::strongly_connected_components(&self.flow.prev);
        for &block in self.normal_inputs.keys() {
            self.flow.prev[block].pop();
        }
        self.first_write.clear();
        for &(slot, block) in self.history.keys() {
            let rank = self.component[block];
            self.first_write
                .entry(slot)
                .and_modify(|r| *r = (*r).min(rank))
                .or_insert(rank);
        }
    }

    pub(super) fn before_write(&self, slot: usize, point: usize) -> bool {
        self.first_write.get(&slot).is_none_or(|&first| {
            if self.component.is_empty() {
                // Local row snapshots are linked before the normal
                // subscriber shortcuts (and their ranks) are available.
                !self.flow.cyclic[point] && first >= point
            } else {
                self.component[self.flow.at[point]] < first
            }
        })
    }

    pub(super) fn initial_block(&self, slot: usize, block: usize) -> bool {
        block == 0
            || (!self.component.is_empty() && self.component[block] < self.first_write[&slot])
    }

    // An unguarded edge with one predecessor carries that predecessor's
    // definition verbatim. Compress the chain before allocating a join.
    // Otherwise a fan-out of W edges after a W-way join copies W sets
    // of W sites even when the arms immediately overwrite that field.
    pub(super) fn incoming_version(
        &mut self,
        slot: usize,
        mut block: usize,
        receiver: Option<usize>,
        inputs: &mut HashMap<(usize, usize, Option<usize>), usize>,
        todo: &mut Vec<(usize, usize, Option<usize>)>,
    ) -> usize {
        let mut path = Vec::new();
        let version = loop {
            let key = (slot, block, receiver);
            if let Some(&v) = inputs.get(&key) {
                // A closed cycle of transparent edges has no seed.
                break if v == usize::MAX {
                    self.version(slot)
                } else {
                    v
                };
            }
            if receiver.is_none()
                && let &[pred] = self.predecessors(block)
            {
                inputs.insert(key, usize::MAX);
                path.push(block);
                if let Some(v) = self.last(slot, pred, usize::MAX) {
                    break v;
                }
                if self.initial_block(slot, pred) {
                    break slot;
                }
                block = pred;
            } else {
                let v = self.version(slot);
                inputs.insert(key, v);
                todo.push((block, v, receiver));
                break v;
            }
        };
        for b in path {
            inputs.insert((slot, b, receiver), version);
        }
        version
    }

    // Sparse reaching definitions. Each (block,slot) join is constructed
    // only on demand. Memoizing before visiting predecessors closes cycles.
    pub(super) fn reaching(
        &mut self,
        slot: usize,
        point: usize,
        receiver: Option<usize>,
        inputs: &mut HashMap<(usize, usize, Option<usize>), usize>,
    ) -> usize {
        if self.before_write(slot, point) {
            return slot;
        }
        let block = self.flow.at[point];
        if let Some(v) = self.last(slot, block, point) {
            return self.under(v, receiver);
        }
        if block == 0 {
            return slot;
        }
        let mut todo = Vec::new();
        let result = self.incoming_version(slot, block, receiver, inputs, &mut todo);
        while let Some((b, to, tag)) = todo.pop() {
            for i in 0..self.predecessors(b).len() {
                let pred = self.predecessors(b)[i];
                let guard = tag.and_then(|tag| {
                    if let Some(&(target, source)) = self.returned.get(&pred)
                        && target == tag
                    {
                        return Some(source);
                    }
                    self.arguments.get(&(b, pred, tag)).copied()
                });
                let mut receiver = guard.or(tag);
                let mut guard = guard;
                if guard.is_none()
                    && let Some(&(binding, point)) = tag.and_then(|v| self.binding_loads.get(&v))
                    && point.is_none_or(|point| {
                        self.flow.at[point] == b && self.last(binding, b, point).is_none()
                    })
                {
                    let version = if let Some(v) = self.last(binding, pred, usize::MAX) {
                        v
                    } else if self.initial_block(binding, pred) {
                        binding
                    } else {
                        self.incoming_version(binding, pred, None, inputs, &mut todo)
                    };
                    guard = Some(version);
                    receiver =
                        if version == binding || self.last(binding, pred, usize::MAX).is_some() {
                            None
                        } else {
                            Some(usize::MAX - 1 - binding)
                        };
                }
                let from = if let Some(v) = self.last(slot, pred, usize::MAX) {
                    self.under(v, receiver)
                } else if self.initial_block(slot, pred) {
                    slot
                } else {
                    self.incoming_version(slot, pred, receiver, inputs, &mut todo)
                };
                // A returned receiver only sees the field versions on
                // edges where that allocation was actually returned. The
                // ordinary, untagged history remains available to aliases.
                if let Some(source) = guard {
                    self.guarded
                        .entry((source, self.owners[&slot]))
                        .or_default()
                        .push((from, to));
                } else {
                    self.copy(from, to);
                }
            }
        }
        result
    }
    pub(super) fn under(&self, version: usize, receiver: Option<usize>) -> usize {
        if let Some(tag) = receiver
            && let Some(&(base, rhs)) = self.replacements.get(&version)
            && base == tag
        {
            rhs
        } else {
            version
        }
    }

    // Follow a projection when its entire inclusion graph has just
    // one supplying value. The empty wildcard slot contributes no sites.
    // A second installation or an uncertain input stops the proof.
    pub(super) fn selection_tags(&self) -> Vec<usize> {
        let mut parent: Vec<_> = (0..self.len()).collect();
        let mut count = vec![0usize; self.len()];
        for &(src, dst) in &self.copies {
            if self.sites(src).is_empty() && !self.incomplete(src) {
                continue;
            }
            count[dst] += 1;
            if count[dst] == 1 && !self.seen.contains(&(dst, dst)) && !self.incomplete(dst) {
                parent[dst] = src;
            } else {
                parent[dst] = dst;
            }
        }
        // An ambiguous slot is not a value identity. Different
        // evaluations may see different versions of the same slot.
        for v in 0..self.len() {
            if self.owners.contains_key(&parent[v]) && count[parent[v]] != 1 {
                parent[v] = v;
            }
        }
        let mut queue: Vec<_> = (0..self.len()).filter(|&i| parent[i] == i).collect();
        let mut roots = vec![usize::MAX; self.len()];
        for &v in &queue {
            roots[v] = v;
        }
        while let Some(i) = queue.pop() {
            for &v in &self.entries[i].uses {
                if parent[v] == i && roots[v] == usize::MAX {
                    roots[v] = roots[i];
                    queue.push(v);
                }
            }
        }
        roots
    }

    // Only copies with a single defining edge preserve the evaluated
    // receiver. A fresh selection, replacement of a binding or a phi
    // starts another tag. Cycles without a ground definition have none.
    pub(super) fn receiver_tags(&self, fixed: impl Fn(usize) -> bool) -> Vec<usize> {
        let n = self.entries.len();
        let mut incoming = vec![0u32; n];
        for &(_, v) in &self.copies {
            incoming[v] += 1;
        }
        let mut tags = vec![usize::MAX; n];
        let mut queue = Vec::new();
        for (i, &count) in incoming.iter().enumerate() {
            if count != 1 || fixed(i) {
                tags[i] = i;
                queue.push(i);
            }
        }
        while let Some(i) = queue.pop() {
            for &v in &self.entries[i].uses {
                if incoming[v] == 1 && tags[v] == usize::MAX {
                    tags[v] = tags[i];
                    queue.push(v);
                }
            }
        }
        tags
    }

    pub(super) fn predecessors(&self, block: usize) -> &[usize] {
        if let Some(input) = self.normal_inputs.get(&block) {
            std::slice::from_ref(input)
        } else {
            &self.flow.prev[block]
        }
    }
    pub(super) fn last(&self, slot: usize, block: usize, point: usize) -> Option<usize> {
        let vs = self.history.get(&(slot, block))?;
        let end = vs.partition_point(|(at, _)| *at <= point);
        vs[..end].last().map(|&(_, v)| v)
    }
    pub(super) fn live_slots(&self, slot: usize, point: usize, mut visit: impl FnMut(usize)) {
        if self.before_write(slot, point) {
            visit(slot);
            return;
        }
        let b = self.flow.at[point];
        if let Some(v) = self.last(slot, b, point) {
            visit(v);
            return;
        }
        if b == 0 {
            visit(slot);
            return;
        }
        let cached = self.live.borrow().get(&(slot, b)).cloned();
        let versions = cached.unwrap_or_else(|| {
            let mut found = Vec::new();
            let mut todo = self.predecessors(b).to_vec();
            let mut seen = HashSet::new();
            while let Some(pred) = todo.pop() {
                if !seen.insert(pred) {
                    continue;
                }
                #[cfg(test)]
                LIVE_VISITS.set(LIVE_VISITS.get() + 1);
                if let Some(v) = self.last(slot, pred, usize::MAX) {
                    found.push(v);
                } else if self.initial_block(slot, pred) {
                    found.push(slot);
                } else {
                    todo.extend_from_slice(self.predecessors(pred));
                }
            }
            let found: std::rc::Rc<[usize]> = found.into();
            self.live
                .borrow_mut()
                .insert((slot, b), std::rc::Rc::clone(&found));
            found
        });
        for &v in versions.iter() {
            visit(v);
        }
    }
    // Record an ordered definition of `slot` at `point`. Additional
    // contexts can precede an earlier lexical point (e.g. a break or
    // return).
    pub(super) fn define(&mut self, slot: usize, point: usize, version: usize) {
        self.invalidate_live();
        self.first_write
            .entry(slot)
            .or_insert(if self.flow.extra.is_empty() { point } else { 0 });
        self.history
            .entry((slot, self.flow.at[point]))
            .or_default()
            .push((point + 1, version));
    }
    pub(super) fn invalidate_live(&mut self) {
        let live = self.live.get_mut();
        if !live.is_empty() {
            live.clear();
        }
    }
    // Use only ordinary, fully grounded definitions to close a private
    // binding. An absent or incomplete predecessor still needs its own
    // ordered query at the use site.
    pub fn cell_sites(&self, cell: usize, point: usize) -> Option<Vec<usize>> {
        let slot = *self.slots.get(&(cell, Role::cell()))?;
        if self.flow.at.get(point).is_none() || self.flow.instances.contains_key(&point) {
            return None;
        }
        let mut sites = Vec::new();
        let mut complete = true;
        self.live_slots(slot, point, |v| {
            complete &= !self.incomplete(v) && !self.sites(v).is_empty();
            sites.extend_from_slice(self.sites(v));
        });
        (complete && !sites.is_empty()).then_some(sites)
    }
    // Group possible peer installations by the selected role. Read
    // from the pre-call version so later stores cannot flow backwards.
    pub fn shared_slots(&self, sites: &[usize]) -> HashSet<Role> {
        let mut roles = HashSet::new();
        for &site in sites {
            for &slot in self.by_site.get(&site).into_iter().flatten() {
                if let Some(r) = self.roles.get(&slot) {
                    roles.insert(r.clone());
                }
            }
        }
        roles
    }
    // Reverse the local containment relation once so overlapping
    // argument and capture graphs can query the same exported sites.
    pub fn containers(&self, mut selected: HashSet<usize>) -> HashSet<usize> {
        let mut parents = HashMap::<_, Vec<_>>::new();
        for (&site, slots) in &self.by_site {
            for &slot in slots {
                for &child in self.sites(slot) {
                    parents.entry(child).or_default().push(site);
                }
            }
        }
        let mut pending: Vec<_> = selected.iter().copied().collect();
        while let Some(site) = pending.pop() {
            for &holder in parents.get(&site).into_iter().flatten() {
                if selected.insert(holder) {
                    pending.push(holder);
                }
            }
        }
        selected
    }

    // Contents at an observation retain canonical site identity. Consumers
    // may import these as initial slots and subsequently replay more writes.
    pub fn snapshot_contents(&self, site: usize, point: usize) -> Vec<(Role, Vec<usize>)> {
        self.by_site
            .get(&site)
            .into_iter()
            .flatten()
            .map(|slot| {
                let mut values = Vec::new();
                self.live_slots(*slot, point, |id| values.push(id));
                (self.roles[slot].clone(), values)
            })
            .collect()
    }

    pub fn export(
        &self,
        id: usize,
        point: usize,
        exported: &mut HashSet<usize>,
        trail: &mut Vec<usize>,
    ) {
        if self.sites(id).is_empty() {
            return;
        }
        let mut work = self.sites(id).to_vec();
        while let Some(site) = work.pop() {
            if exported.insert(site) {
                trail.push(site);
                for &slot in self.by_site.get(&site).into_iter().flatten() {
                    self.live_slots(slot, point, |id| work.extend_from_slice(self.sites(id)));
                }
            }
        }
    }
    pub fn current_origin<T>(
        &self,
        root: usize,
        point: usize,
        origin: impl Fn(usize) -> Option<T>,
        deep: impl Fn(usize) -> Option<T>,
    ) -> Option<T> {
        let fallback = deep(root)?;
        if self.history.is_empty() {
            return Some(fallback);
        }
        let mut pending = self.sites(root).to_vec();
        let mut seen = HashSet::new();
        while let Some(site) = pending.pop() {
            if !seen.insert(site) {
                continue;
            }
            for &slot in self.by_site.get(&site).into_iter().flatten() {
                let mut found = None;
                self.live_slots(slot, point, |current| {
                    if found.is_none() {
                        found = origin(current);
                    }
                    if deep(current).is_some() {
                        pending.extend_from_slice(self.sites(current));
                    }
                });
                if found.is_some() {
                    return found;
                }
            }
        }
        None
    }
    pub(super) fn version(&mut self, slot: usize) -> usize {
        #[cfg(test)]
        measure(|m| m.versions += 1);
        let next = self.entries.len();
        self.entries.push(Entry::default());
        self.contents.push((next, self.owners[&slot]));
        next
    }

    // The first inclusion solution supplies an upper bound on receivers.
    // Split only certain singleton writes. A read is guarded by the site's
    // actual reachability in the refined solution, including late copies.
    pub fn control(&mut self, events: &[Action]) {
        if self.flow.at.is_empty() {
            self.invalidate_live();
            self.flow = Flow::build(events.iter().map(|a| match a {
                Action::Control(b) => Some(*b),
                _ => None,
            }));
        }
    }
    // Demand the RHS relative to a particular reaching destination. A
    // temporary node is a phi over compatible incoming edges. Publish it
    // before following predecessors so cycles close on their own port.
    pub(super) fn source(
        &mut self,
        bindings: &Bindings,
        cache: &mut HashMap<(usize, usize, usize), usize>,
        base: usize,
        value: usize,
        site: usize,
    ) -> usize {
        let paired = |a, b| {
            let (x, left) = bindings.columns.get(&a)?;
            let (y, right) = bindings.columns.get(&b)?;
            (x == y).then(|| left.iter().copied().zip(right.iter().copied()))
        };
        if paired(base, value).is_none() {
            return value;
        }
        let key = (base, value, site);
        if let Some(&v) = cache.get(&key) {
            return v;
        }
        let mut todo = vec![(base, value)];
        let port = self.entries.len();
        self.entries.push(Entry::default());
        cache.insert(key, port);
        while let Some((base, value)) = todo.pop() {
            let out = cache[&(base, value, site)];
            for (a, b) in paired(base, value).expect("paired ports") {
                #[cfg(test)]
                PAIR_PROBES.set(PAIR_PROBES.get() + 1);
                if paired(a, b).is_some() {
                    let input = *cache.entry((a, b, site)).or_insert_with(|| {
                        let input = self.entries.len();
                        self.entries.push(Entry::default());
                        todo.push((a, b));
                        input
                    });
                    self.copy(input, out);
                } else {
                    self.guarded.entry((a, site)).or_default().push((b, out));
                }
            }
        }
        port
    }

    pub(super) fn bind_outputs(
        &mut self,
        upper: &Storage,
        outputs: Vec<Output>,
        definitions: &Definitions,
        inputs: &mut HashMap<(usize, usize, Option<usize>), usize>,
        repeated: &impl Fn(usize, usize) -> bool,
    ) {
        // Reserve every post-state first so a back edge can refer to it.
        let mut pending = Vec::new();
        for Output {
            start,
            end,
            ops,
            result,
        } in outputs
        {
            if self.flow.instances.contains_key(&start)
                || self.flow.instances.contains_key(&(end - 1))
                || ops.iter().any(|op| match *op {
                    Transfer::Write(base, ..) => {
                        !matches!(upper.sites(base),[site] if !repeated(base,*site))
                    }
                    Transfer::Read(..) | Transfer::Bind(..) => false,
                })
            {
                continue;
            }
            self.invalidate_live();
            self.normal_inputs
                .insert(self.flow.at[end], self.flow.at[start]);
            let mut last = HashMap::new();
            let mut writes = Vec::new();
            for op in &ops {
                if let Transfer::Write(base, role, _) = op {
                    let site = upper.sites(*base)[0];
                    let slot = self.slot(site, role.clone());
                    let version = self.version(slot);
                    last.insert(slot, version);
                    writes.push((site, slot, version));
                }
            }
            for (slot, version) in last {
                self.history
                    .entry((slot, self.flow.at[end]))
                    .or_default()
                    .insert(0, (end, version));
            }
            pending.push((start, ops, writes, result));
        }
        self.index_write_order();
        let mut returns = HashMap::<usize, HashSet<usize>>::new();
        for (start, ops, writes, result) in pending {
            let mut writes = writes.into_iter();
            let values = definitions.instantiate(self, &ops);
            let bound = |id| *values.get(&id).unwrap_or(&id);
            if let Some((port, target)) = result
                && let Some(&source) = values.get(&definitions.root(port))
                && source != port
            {
                returns.entry(port).or_default().insert(target);
                self.copy(source, target);
            }
            let mut current = HashMap::new();
            for op in ops {
                #[cfg(test)]
                TRANSFER_VISITS.set(TRANSFER_VISITS.get() + 1);
                let mut reaching = |graph: &mut Self, slot, local: bool| {
                    *current.entry(slot).or_insert_with(|| {
                        if local {
                            slot
                        } else {
                            graph.reaching(slot, start, None, inputs)
                        }
                    })
                };
                match op {
                    Transfer::Bind(..) => (),
                    Transfer::Read(base, role, result) => {
                        let source = bound(base);
                        let out = values[&result];
                        self.loads.push((source, out));
                        for &site in upper.sites(definitions.lexical(base)) {
                            for r in [
                                role.clone(),
                                if role == Role::Any {
                                    Role::All
                                } else {
                                    Role::Any
                                },
                            ] {
                                let slot = self.slot(site, r);
                                // Only the initial version refers to the
                                // constructor. A later definition already
                                // carries its own evaluated RHS.
                                let local = definitions.private.contains(&site)
                                    && matches!(role, Role::Key | Role::Value | Role::Element);
                                let input = reaching(self, slot, local);
                                let input = bound(input);
                                self.guarded
                                    .entry((source, site))
                                    .or_default()
                                    .push((input, out));
                            }
                        }
                    }
                    Transfer::Write(base, _, value) => {
                        #[cfg(test)]
                        OUTPUT_WRITES.set(OUTPUT_WRITES.get() + 1);
                        let (site, slot, version) = writes.next().expect("reserved write");
                        let receiver = bound(base);
                        let source = bound(value);
                        self.guarded
                            .entry((receiver, site))
                            .or_default()
                            .push((source, version));
                        let old = bound(reaching(self, slot, false));
                        self.bypass.entry(receiver).or_default().push(Bypass {
                            old: vec![(site, old, version)],
                            held: None,
                        });
                        current.insert(slot, version);
                    }
                }
            }
        }
        // The upper bound needs the unspecialized return edges. In
        // the ordered graph replace only edges with a complete binding,
        // before any inclusion facts have propagated from the ports.
        if !returns.is_empty() {
            self.copies
                .retain(|&(from, to)| !returns.get(&from).is_some_and(|edges| edges.contains(&to)));
            for (port, edges) in returns {
                self.entries[port].uses.retain(|to| !edges.contains(to));
            }
        }
    }

    pub(super) fn index_definitions(
        &mut self,
        upper: &Storage,
        loads: &[(usize, Role, usize)],
        stores: &[(usize, usize, crate::diagnostics::Span, Role)],
        bindings: &Bindings,
        repeated: &impl Fn(usize, usize) -> bool,
    ) -> Definitions {
        // Push a receiver demand backwards through selectors. The
        // selected value and its base are read at the original load, so
        // later writes never change an already saved argument.
        let mut definitions = Definitions::default();
        if !bindings.columns.is_empty() {
            for (base, role, out) in loads {
                definitions
                    .projected
                    .entry(*out)
                    .and_modify(|v| *v = None)
                    .or_insert_with(|| Some((*base, role.clone())));
            }
            // A unique copy of a result carries the same evaluated
            // projection. Stop at formal columns, sites and load ports.
            let returns: HashSet<_> = bindings
                .results
                .values()
                .flatten()
                .map(|&(_, out)| out)
                .collect();
            definitions.roots = self.receiver_tags(|i| {
                returns.contains(&i)
                    || bindings.columns.contains_key(&i)
                    || definitions.projected.contains_key(&i)
                    || self.seen.contains(&(i, i))
            });
            // Index only lexical edges, before ordered versions or
            // subscription ports can introduce additional predecessors.

            for &(from, out) in &self.copies {
                if definitions.roots[out] == out
                    && !returns.contains(&out)
                    && !bindings.columns.contains_key(&out)
                    && !definitions.projected.contains_key(&out)
                    && !self.seen.contains(&(out, out))
                {
                    definitions.add(definitions.root(from), out);
                }
            }
            for &(_, out) in &self.copies {
                definitions.projected.remove(&out);
            }
            // Only nonescaping sites can use local collection versions.
            // A transfer through a formal can have many consumers, so a
            // read supplied to another row must keep its evaluated port.
            for &site in bindings.allocations.keys() {
                if upper.sites(site) == [site] && self.entries[site].uses.is_empty() {
                    definitions.private.insert(site);
                }
            }
            for &(value, base, _, ref role) in stores {
                definitions.private.remove(&definitions.root(value));
                let base = definitions.root(base);
                if bindings.allocations.contains_key(&base) {
                    definitions
                        .slots
                        .entry((base, role.clone()))
                        .or_insert_with(|| self.slot(base, role.clone()));
                }
                for &site in upper.sites(base) {
                    definitions.modified.insert(site);
                    if base != site || matches!(role, Role::Any | Role::All) {
                        definitions.private.remove(&site);
                    }
                }
            }
            for (_, args) in bindings.columns.values() {
                for &id in args {
                    let id = definitions.root(id);
                    definitions.passed.insert(id);
                }
            }
            if bindings.has_results() {
                definitions.index_receivers(upper, repeated);
            }
            for site in 0..definitions.roots.len() {
                for i in 0..self.entries[site].watches.len() {
                    let (role, child, store) = &self.entries[site].watches[i];
                    if *store {
                        let child = definitions.root(*child);
                        definitions.private.remove(&child);
                        if upper.sites(site) == [site]
                            && (!repeated(site, site) || bindings.allocations.contains_key(&site))
                        {
                            let role = role.clone();
                            let slot = self.slot(site, role.clone());
                            definitions.add(child, slot);
                            if bindings.allocations.contains_key(&site) {
                                definitions.slots.insert((site, role), slot);
                                definitions
                                    .initializers
                                    .entry(site)
                                    .or_default()
                                    .push(child);
                            }
                        }
                    }
                }
            }
        }
        definitions
    }

    pub(super) fn link_local_definitions(
        &mut self,
        events: &[Action],
        bindings: &Bindings,
        definitions: &mut Definitions,
        local_writes: Vec<LocalWrite>,
        loads: &[(usize, Role, usize)],
        reads: impl Iterator<Item = (usize, usize)>,
    ) {
        // Reuse the lexical CFG and its sparse reaching definitions.
        // A fresh allocation starts at its initializer on entry to
        // this row. Only collection and possibly repeated writes
        // also have a dependency on the previous definition.
        let mut entries = HashMap::new();
        for (i, event) in events.iter().enumerate() {
            if let Action::Control(Boundary::OpenRow(row)) = *event {
                entries.insert(row, self.flow.at[i + 1]);
            }
        }
        let mut local_inputs = HashMap::new();
        for &LocalWrite { slot, .. } in &local_writes {
            let row = bindings.allocations[&self.owners[&slot]];
            if let Some(&entry) = entries.get(&row) {
                local_inputs.insert((slot, entry, None), slot);
            }
        }
        let first = self.copies.len();
        for LocalWrite {
            slot,
            point: i,
            next,
            value,
            weak,
        } in local_writes
        {
            definitions.add(value, next);
            if weak {
                // An empty private collection contributes no operand
                // to a union. Its slot still participates in cycles.
                if matches!(self.roles[&slot], Role::Element | Role::Key | Role::Value) {
                    definitions.sources.entry(slot).or_default();
                }
                let previous = self.reaching(slot, i, None, &mut local_inputs);
                definitions.add(previous, next);
            }
        }
        for (i, k) in reads {
            let (base, ref role, out) = loads[k];
            let site = definitions.root(base);
            if definitions.local(site)
                && definitions.modified.contains(&site)
                && matches!(definitions.projected.get(&out), Some(Some(_)))
                && let Some(&slot) = definitions.slots.get(&(site, role.clone()))
            {
                let version = self.reaching(slot, i, None, &mut local_inputs);
                definitions.add(version, out);
                definitions.snapshots.insert(out);
            }
        }
        for &(src, dst) in &self.copies[first..] {
            definitions.add(src, dst);
        }
    }

    pub(super) fn index_arguments(
        &mut self,
        events: &[Action],
        bindings: &Bindings,
        upper: &Storage,
    ) {
        let mut calls = HashMap::<usize, Vec<usize>>::new();
        for (i, event) in events.iter().enumerate() {
            if let Action::Control(Boundary::OpenRow(row) | Boundary::Subscribe(row)) = *event {
                calls.entry(row).or_default().push(i);
            }
        }
        for (&formal, (row, actuals)) in &bindings.columns {
            if actuals.len() < 2 || upper.sites(formal).len() < 2 {
                continue;
            }
            let Some(points) = calls.get(row) else {
                continue;
            };
            if points.len() != actuals.len()
                || !matches!(events[points[0]], Action::Control(Boundary::OpenRow(_)))
            {
                continue;
            }
            let entry = self.flow.at[points[0] + 1];
            for (&point, &actual) in points.iter().zip(actuals) {
                let pred = self.flow.at[point];
                self.arguments.insert((entry, pred, formal), actual);
            }
        }
    }

    pub(super) fn link_bypass(
        &mut self,
        (i, base, mut rule, weak): (usize, usize, Bypass, bool),
        multiple: Option<&HashSet<usize>>,
        repeated: &impl Fn(usize, usize) -> bool,
        inputs: &mut HashMap<(usize, usize, Option<usize>), usize>,
    ) {
        let many = weak && rule.old.len() > 1;
        for (site, old, next) in &mut rule.old {
            if !many || multiple.is_some_and(|m| m.contains(old)) {
                *old = self.reaching(*old, i, None, inputs);
            }
            if weak || repeated(base, *site) {
                self.copy(*old, *next);
            }
        }
        rule.old
            .retain(|&(site, _, _)| !weak && !repeated(base, site));
        if !rule.old.is_empty() {
            self.bypass.entry(base).or_default().push(rule);
        }
    }

    pub(super) fn multiple_writes(&self) -> HashSet<usize> {
        // A weak write is an inclusion. If this is the only definition
        // of its slot, a back edge can add only the definition itself.
        // Bypass that redundant cycle directly to the initializer. This
        // matters for a shared write with many possible receiver sites.
        let mut multiple = HashSet::new();
        let mut seen = HashSet::new();
        for (&(slot, _), history) in &self.history {
            if !seen.insert(slot) || history.len() > 1 {
                multiple.insert(slot);
            }
        }
        multiple
    }
    pub(super) fn seed_observations(
        &self,
        events: &[Action],
        bindings: &Bindings,
        upper: &Storage,
        stores: &[(usize, usize, crate::diagnostics::Span, Role)],
        repeated: &impl Fn(usize, usize) -> bool,
        inputs: &mut HashMap<(usize, usize, Option<usize>), usize>,
    ) {
        // A new observation invokes the producer again. Its private
        // allocations start at their constructors, even if a previous
        // subscriber subsequently replaced one of their fields. Keep
        // repeated sites and installations into other storage weak.
        if !bindings.observed.is_empty() {
            let mut fresh = bindings.observed.clone();
            for (value, _, _, _) in stores {
                for site in upper.sites(*value) {
                    fresh.remove(site);
                }
            }
            let entries: HashMap<_, _> = events
                .iter()
                .enumerate()
                .filter_map(|(i, e)| match e {
                    Action::Control(Boundary::OpenRow(row)) => Some((*row, self.flow.at[i + 1])),
                    _ => None,
                })
                .collect();
            for (&slot, &site) in &self.owners {
                if fresh.contains(&site)
                    && !repeated(site, site)
                    && let Some(&entry) = entries.get(&bindings.allocations[&site])
                {
                    inputs.insert((slot, entry, None), slot);
                }
            }
        }
    }
    pub(super) fn index_binding(
        &mut self,
        upper: &Storage,
        load: &(usize, Role, usize),
        i: usize,
        repeated: &impl Fn(usize, usize) -> bool,
        tags: &mut Option<Vec<usize>>,
    ) {
        let (base, ref role, to) = *load;
        if *role == Role::cell()
            && upper.sites(to).len() > 1
            && let &[site] = upper.sites(base)
            && !repeated(base, site)
            && !self.flow.cyclic[i]
            && self.flow.extra.is_empty()
        {
            let slot = self.slot(site, role.clone());
            let tags = tags.get_or_insert_with(|| upper.selection_tags());
            if tags[to] != usize::MAX {
                self.binding_loads.insert(tags[to], (slot, Some(i)));
                // Virtual tags beyond the value graph are
                // active only upstream of the evaluated load.
                self.binding_loads
                    .insert(usize::MAX - 1 - slot, (slot, None));
            }
        }
    }
    // Capability-qualified projections share physical slots. Canonicalize only
    // the memory solver's view; summary paths retain the access qualifier.
    pub(super) fn canonical_loads(
        loads: &[(usize, Role, usize)],
    ) -> std::borrow::Cow<'_, [(usize, Role, usize)]> {
        if loads.iter().any(|(_, role, _)| *role == Role::GuardedCell) {
            std::borrow::Cow::Owned(
                loads
                    .iter()
                    .map(|(from, role, to)| (*from, role.clone().storage(), *to))
                    .collect(),
            )
        } else {
            std::borrow::Cow::Borrowed(loads)
        }
    }
    pub fn ordered(
        &mut self,
        upper: &Storage,
        events: &[Action],
        loads: &[(usize, Role, usize)],
        stores: &[(usize, usize, crate::diagnostics::Span, Role)],
        bindings: &Bindings,
        repeated: impl Fn(usize, usize) -> bool,
    ) {
        let canonical = Self::canonical_loads(loads);
        let loads = canonical.as_ref();
        self.wildcard_reads |= loads.iter().any(|(_, r, _)| *r == Role::Any);
        self.control(events);
        let live = self.flow.reachable();
        let mut inputs = HashMap::new();
        let mut actions = Vec::new();
        let mut tags = None;
        let mut tagged = HashMap::new();
        let mut definitions = self.index_definitions(upper, loads, stores, bindings, &repeated);
        let projected = &definitions.projected;
        let mut local_writes = Vec::new();
        let mut filtered = HashMap::<usize, Vec<(usize, usize)>>::new();
        // Allocate all definitions before linking back-edges.
        for i in (0..events.len()).chain(events.len() + 1..self.flow.at.len()) {
            let a = &events[if i < events.len() {
                i
            } else {
                self.flow.extra[i - events.len() - 1]
            }];
            if !live[self.flow.at[i]] {
                continue;
            }
            match *a {
                Action::Write(k) | Action::Publish(k) => {
                    let (value, base, _, role) = &stores[k];
                    let mut rule = Bypass::default();
                    for &site in upper.sites(*base) {
                        let slot = self.slot(site, role.clone());
                        if tags.is_none()
                            && upper.sites(*base).len() > 1
                            && matches!(role, Role::Field(_))
                        {
                            tags = Some(upper.selection_tags());
                        }
                        let origin = |v: usize| {
                            definitions
                                .roots
                                .get(v)
                                .copied()
                                .filter(|&id| id != usize::MAX)
                                .unwrap_or(v)
                        };
                        let mut root = origin(*value);
                        let mut path = Vec::new();
                        // Cache successful and unpaired prefixes. A saved
                        // selection keeps its original load point at every use.
                        while !tagged.contains_key(&(*base, root, site))
                            && let Some(&Some((parent, _))) = projected.get(&root)
                        {
                            #[cfg(test)]
                            PROJECTION_VISITS.set(PROJECTION_VISITS.get() + 1);
                            path.push(root);
                            root = origin(parent);
                            if path.len() > projected.len() {
                                root = *value;
                                path.clear();
                                break;
                            }
                        }
                        let mut source =
                            tagged
                                .get(&(*base, root, site))
                                .copied()
                                .unwrap_or_else(|| {
                                    self.source(bindings, &mut tagged, *base, root, site)
                                });
                        if source == root {
                            for selected in path {
                                tagged.insert((*base, selected, site), selected);
                            }
                            source = *value;
                        } else {
                            for selected in path.into_iter().rev() {
                                let out = self.entries.len();
                                self.entries.push(Entry::default());
                                filtered.entry(selected).or_default().push((source, out));
                                self.loads.push((source, out));
                                tagged.insert((*base, selected, site), out);
                                source = out;
                            }
                        }
                        let next = self.version(slot);
                        if definitions.local(site) && origin(*base) == site {
                            local_writes.push(LocalWrite {
                                slot,
                                point: i,
                                next,
                                value: origin(*value),
                                weak: matches!(a, Action::Publish(_)) || repeated(*base, site),
                            });
                        }
                        if let Some(tags) = &tags
                            && tags[*base] != usize::MAX
                            && !repeated(*base, site)
                            && !self.flow.cyclic[i]
                            && matches!(a, Action::Write(_))
                            && matches!(role, Role::Field(_))
                        {
                            self.replacements.insert(next, (tags[*base], source));
                        }
                        self.define(slot, i, next);
                        self.guarded
                            .entry((*base, site))
                            .or_default()
                            .push((source, next));
                        if self.wildcard_reads && *role != Role::Any {
                            let all = self.slot(site, Role::All);
                            self.copy(next, all);
                        }
                        // Aggregated collection elements are weak updates.
                        rule.old.push((site, slot, next));
                    }
                    actions.push((i, *base, rule, None, matches!(a, Action::Publish(_))));
                }
                Action::Returned(target, source) if upper.sites(target).len() > 1 => {
                    let tags = tags.get_or_insert_with(|| upper.selection_tags());
                    self.returned
                        .insert(self.flow.at[i], (tags[target], source));
                }
                Action::Load(k) => {
                    let (base, _, to) = loads[k];
                    self.index_binding(upper, &loads[k], i, &repeated, &mut tags);
                    self.loads.push((base, to));
                    actions.push((i, base, Bypass::default(), Some(k), false));
                }
                _ => {}
            }
        }
        if !bindings.columns.is_empty() {
            self.seed_observations(events, bindings, upper, stores, &repeated, &mut inputs);
            self.index_arguments(events, bindings, upper);
            if !self.arguments.is_empty() && tags.is_none() {
                tags = Some(upper.selection_tags());
            }
            if !local_writes.is_empty() {
                self.link_local_definitions(
                    events,
                    bindings,
                    &mut definitions,
                    local_writes,
                    loads,
                    actions
                        .iter()
                        .filter_map(|&(i, _, _, load, _)| Some((i, load?))),
                );
            }
            let outputs = bindings.outputs(events, stores, loads, self, &mut definitions, upper);
            self.bind_outputs(upper, outputs, &definitions, &mut inputs, &repeated);
        } else {
            self.index_write_order();
        }
        let multiple = actions
            .iter()
            .any(|(_, _, rule, _, weak)| *weak && rule.old.len() > 1)
            .then(|| self.multiple_writes());
        for (i, base, rule, load, weak) in actions {
            if let Some(k) = load {
                let (_, role, value) = &loads[k];
                for &site in upper.sites(base) {
                    let slot = self.slot(site, role.clone());
                    let tag = tags.as_ref().map(|tags| tags[base]).filter(|&id| {
                        id != usize::MAX
                            && matches!(role, Role::Field(_))
                            && upper.sites(base).len() > 1
                    });
                    let old = self.reaching(slot, i, tag, &mut inputs);
                    let other = self.slot(
                        site,
                        if *role == Role::Any {
                            Role::All
                        } else {
                            Role::Any
                        },
                    );
                    let any = self.reaching(other, i, None, &mut inputs);
                    self.guarded
                        .entry((base, site))
                        .or_default()
                        .extend([(old, *value), (any, *value)]);
                    if let Some(pairs) = filtered.get(value) {
                        for &(parent, out) in pairs {
                            self.guarded
                                .entry((parent, site))
                                .or_default()
                                .extend([(old, out), (any, out)]);
                        }
                    }
                }
            } else {
                self.link_bypass(
                    (i, base, rule, weak),
                    multiple.as_ref(),
                    &repeated,
                    &mut inputs,
                );
            }
        }
        #[cfg(test)]
        VERSION_PEAK.set(VERSION_PEAK.get().max(self.contents.len()));
    }
}
